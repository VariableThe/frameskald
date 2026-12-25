//! Read-only reachability checks for the recording controller on Hyprland.
use std::env;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::AppResult;

const REQUEST: &[u8] = b"[[BATCH]]j/clients;j/monitors";
const MAX_REPLY: usize = 1024 * 1024;
const POLL: Duration = Duration::from_millis(300);
const IPC_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlKey {
    pid: u32,
    address: String,
    stable: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Client {
    pid: u32,
    address: String,
    stable_id: String,
    mapped: bool,
    hidden: bool,
    visible: bool,
    accepts_input: bool,
    monitor: i32,
    workspace: Workspace,
    pinned: bool,
    size: [i32; 2],
}

#[derive(Deserialize)]
struct Workspace {
    id: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Monitor {
    id: i32,
    dpms_status: bool,
    disabled: bool,
    active_workspace: Workspace,
    special_workspace: Workspace,
}

pub struct StopWatch {
    path: PathBuf,
    identity: (u64, u64),
}

impl StopWatch {
    pub fn local() -> AppResult<Self> {
        let root = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or("No local Hyprland runtime directory.")?;
        let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE")?;
        if sig.is_empty()
            || sig.len() > 128
            || !sig
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("Invalid local Hyprland session identity.".into());
        }
        let path = root.join("hypr").join(sig).join(".socket.sock");
        let identity = socket_id(&path)?;
        Ok(Self { path, identity })
    }

    pub async fn control(&self, pid: u32) -> AppResult<Option<ControlKey>> {
        let data = tokio::time::timeout(IPC_TIMEOUT, self.snapshot()).await??;
        select_control(&data, pid)
    }

    pub async fn until_unreachable(&self, key: &ControlKey) {
        let mut ticks = tokio::time::interval(POLL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            // Missing fields, changed compositor, malformed/oversized snapshots,
            // or an unreachable/replaced controller all fail closed.
            if !matches!(self.control(key.pid).await, Ok(Some(actual)) if &actual == key) {
                return;
            }
        }
    }

    async fn snapshot(&self) -> AppResult<Vec<u8>> {
        if socket_id(&self.path)? != self.identity {
            return Err("Hyprland changed sessions.".into());
        }
        // Short-lived connection. Do not leave the synchronous Hyprland control
        // socket open between requests, or send anything client-configurable.
        let mut socket = UnixStream::connect(&self.path).await?;
        socket.write_all(REQUEST).await?;
        let mut data = Vec::new();
        socket
            .take((MAX_REPLY + 1) as u64)
            .read_to_end(&mut data)
            .await?;
        if data.len() > MAX_REPLY || socket_id(&self.path)? != self.identity {
            return Err("Hyprland returned an invalid control snapshot.".into());
        }
        Ok(data)
    }
}

fn socket_id(path: &Path) -> AppResult<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != rustix::process::getuid().as_raw() {
        return Err("The Hyprland control socket is not owned by this user.".into());
    }
    Ok((meta.dev(), meta.ino()))
}

fn select_control(data: &[u8], expected_pid: u32) -> AppResult<Option<ControlKey>> {
    let mut payload = serde_json::Deserializer::from_slice(data);
    // Serde skips unrelated fields, including other windows' titles and classes.
    let clients = Vec::<Client>::deserialize(&mut payload)?;
    let outputs = Vec::<Monitor>::deserialize(&mut payload)?;
    payload.end()?;
    let mut own_clients = clients.into_iter().filter(|item| item.pid == expected_pid);
    let Some(window) = own_clients.next() else {
        return Ok(None);
    };
    if own_clients.next().is_some()
        || !window.mapped
        || window.hidden
        || !window.visible
        || !window.accepts_input
        || window.size[0] <= 0
        || window.size[1] <= 0
        || window.address.is_empty()
        || window.stable_id.is_empty()
    {
        return Ok(None);
    }
    let Some(output) = outputs.into_iter().find(|item| {
        item.id == window.monitor && item.id >= 0 && !item.disabled && item.dpms_status
    }) else {
        return Ok(None);
    };

    // A special workspace can cover the ordinary one; use a conservative check.
    let Some(own_workspace) = window.workspace.id else {
        return Ok(None);
    };
    let Some(active_workspace) = output.active_workspace.id else {
        return Ok(None);
    };
    let on_visible_workspace =
        if let Some(special) = output.special_workspace.id.filter(|id| *id != 0) {
            own_workspace == special
        } else {
            window.pinned || own_workspace == active_workspace
        };
    if !on_visible_workspace {
        return Ok(None);
    }
    Ok(Some(ControlKey {
        pid: window.pid,
        address: window.address,
        stable: window.stable_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn client() -> Value {
        json!({"pid":17,"address":"0xabc","stableId":"stable-1","mapped":true,"hidden":false,
            "visible":true,"acceptsInput":true,"monitor":0,"size":[360,120],"workspace":{"id":1},"pinned":false})
    }
    fn monitor() -> Value {
        json!({"id":0,"dpmsStatus":true,"disabled":false,"activeWorkspace":{"id":1},"specialWorkspace":{"id":0}})
    }
    fn check(view: Value, display: Value) -> AppResult<Option<ControlKey>> {
        select_control(format!("{view}\n{display}").as_bytes(), 17)
    }

    #[test]
    fn reachability_fails_closed() {
        let view = json!([client()]);
        let shown = check(view.clone(), json!([monitor()])).unwrap();
        assert!(shown.is_some());
        let mut real_shape = monitor();
        real_shape["specialWorkspace"] = json!({});
        assert!(check(view.clone(), json!([real_shape])).unwrap().is_some());
        let mut no_workspace = monitor();
        no_workspace["activeWorkspace"] = json!({});
        assert!(
            check(view.clone(), json!([no_workspace]))
                .unwrap()
                .is_none()
        );

        for (field, value) in [
            ("mapped", false),
            ("visible", false),
            ("acceptsInput", false),
            ("hidden", true),
        ] {
            let mut view = view.clone();
            view[0][field] = json!(value);
            assert!(check(view, json!([monitor()])).unwrap().is_none());
        }
        let mut other = monitor();
        other["activeWorkspace"]["id"] = json!(2);
        assert!(check(view.clone(), json!([other])).unwrap().is_none());
        let mut sleeping = monitor();
        sleeping["dpmsStatus"] = json!(false);
        assert!(check(view.clone(), json!([sleeping])).unwrap().is_none());
        assert!(check(json!([]), json!([monitor()])).unwrap().is_none());
        assert!(
            check(json!([client(), client()]), json!([monitor()]))
                .unwrap()
                .is_none()
        );
        let mut replaced = client();
        replaced["stableId"] = json!("stable-2");
        assert_ne!(check(json!([replaced]), json!([monitor()])).unwrap(), shown);
        assert!(select_control(b"[]", 17).is_err());
    }
}
