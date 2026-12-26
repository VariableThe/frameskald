//! Window-only capture through the XDG ScreenCast portal.
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use rustix::net::{Shutdown, shutdown};
use tokio::sync::watch;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, Proxy, proxy::SignalStream};

use crate::AppResult;

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const WINDOW: u32 = 2;
const CURSOR_HIDDEN: u32 = 1;
const TIMEOUT: Duration = Duration::from_secs(75);

type Reply = HashMap<String, OwnedValue>;
type Streams = Vec<(u32, Reply)>;

pub(super) enum Target {
    Serial(u64),
    Node(u32),
}

pub(super) struct WindowGrant {
    conn: Connection,
    session: OwnedObjectPath,
    closed: SignalStream<'static>,
    pub fd: OwnedFd,
    pub target: Target,
}

pub(super) async fn wait_for_stop(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|value| *value).await;
}

impl WindowGrant {
    pub async fn acquire(stop: &mut watch::Receiver<bool>) -> AppResult<Self> {
        let conn = tokio::time::timeout(Duration::from_secs(5), Connection::session()).await??;
        let result = tokio::select! {
            biased;
            _ = wait_for_stop(stop) => Err("Stopped before the window grant.".into()),
            result = tokio::time::timeout(TIMEOUT, grant(&conn)) => match result {
                Ok(result) => result,
                Err(_) => Err("The window chooser timed out.".into()),
            },
        };
        match result {
            Ok((session, fd, target, closed)) => Ok(Self {
                conn,
                session,
                closed,
                fd,
                target,
            }),
            Err(err) => {
                // A new bus connection owns all pending requests and sessions for this attempt.
                // Disconnect even if the user stopped while the chooser was open.
                let _ = tokio::time::timeout(Duration::from_secs(1), conn.close()).await;
                Err(err)
            }
        }
    }

    pub async fn closed(&mut self) {
        let _ = self.closed.next().await;
    }

    pub async fn release(self) {
        drop(self.closed);
        async fn close(conn: &Connection, path: OwnedObjectPath) -> zbus::Result<()> {
            let proxy = Proxy::new(conn, SERVICE, path, SESSION).await?;
            proxy.call::<_, _, ()>("Close", &()).await
        }
        // Start revocation now, concurrently with the caller's EOS request.
        // The local deadline is a failsafe if the server fails to revoke, and
        // gives a responsive encoder a brief chance to queue EOS first.
        let cutoff = Duration::from_millis(100);
        let _ = tokio::join!(
            tokio::time::timeout(cutoff, close(&self.conn, self.session)),
            tokio::time::sleep(cutoff),
        );
        let _ = shutdown(&self.fd, Shutdown::Both);
        let _ = tokio::time::timeout(Duration::from_secs(1), self.conn.close()).await;
    }
}

async fn grant(
    conn: &Connection,
) -> AppResult<(OwnedObjectPath, OwnedFd, Target, SignalStream<'static>)> {
    let proxy = Proxy::new(conn, SERVICE, PATH, SCREENCAST).await?;
    let source_types: u32 = proxy.get_property("AvailableSourceTypes").await?;
    let cursor_modes: u32 = proxy.get_property("AvailableCursorModes").await?;
    if source_types & WINDOW == 0 {
        return Err(
            "The desktop portal cannot share an individual window. No monitor fallback.".into(),
        );
    }
    if cursor_modes & CURSOR_HIDDEN == 0 {
        return Err("This desktop portal does not offer hidden-cursor recording.".into());
    }

    let session_token = token();
    let expected_session = format!("{PATH}/session/{}/{}", sender_segment(conn)?, session_token);
    let mut response = request(conn, &proxy, token(), "CreateSession", |request_token| {
        (HashMap::from([
            ("handle_token", Value::from(request_token)),
            ("session_handle_token", Value::from(session_token)),
        ]),)
    })
    .await?;
    let handle: String = response
        .remove("session_handle")
        .ok_or("The desktop portal did not create a session.")?
        .try_into()?;
    if handle != expected_session {
        return Err("The desktop portal returned an unexpected session path.".into());
    }
    // The protocol conveys this object path in a string for historical compatibility.
    let session: OwnedObjectPath = handle.try_into()?;
    let session_proxy = Proxy::new(conn, SERVICE, session.clone(), SESSION).await?;
    let closed = session_proxy.receive_signal("Closed").await?;

    request(conn, &proxy, token(), "SelectSources", |request_token| {
        (
            &session,
            HashMap::from([
                ("handle_token", Value::from(request_token)),
                ("types", Value::from(WINDOW)),
                ("multiple", Value::from(false)),
                ("cursor_mode", Value::from(CURSOR_HIDDEN)),
                ("persist_mode", Value::from(0u32)),
            ]),
        )
    })
    .await?;
    let mut response = request(conn, &proxy, token(), "Start", |request_token| {
        (
            &session,
            "",
            HashMap::from([("handle_token", Value::from(request_token))]),
        )
    })
    .await?;

    let streams: Streams = response
        .remove("streams")
        .ok_or("The desktop portal did not provide a stream.")?
        .try_into()?;
    let target = verify_window(streams)?;
    let fd: zbus::zvariant::OwnedFd = proxy
        .call(
            "OpenPipeWireRemote",
            &(&session, HashMap::<String, Value<'_>>::new()),
        )
        .await?;
    Ok((session, fd.into(), target, closed))
}

fn verify_window(streams: Streams) -> AppResult<Target> {
    let mut streams = streams.into_iter();
    let (node, mut fields) = streams
        .next()
        .ok_or("The desktop portal returned no stream.")?;
    if streams.next().is_some() {
        return Err("The portal returned more than one stream. Recording canceled.".into());
    }
    if fields
        .remove("source_type")
        .and_then(|v| u32::try_from(v).ok())
        != Some(WINDOW)
    {
        return Err("The portal did not identify the selected source as a single window. Recording canceled.".into());
    }
    if let Some(serial) = fields
        .remove("pipewire-serial")
        .and_then(|v| u64::try_from(v).ok())
        .filter(|v| *v != 0)
    {
        return Ok(Target::Serial(serial));
    }
    if node == 0 {
        return Err("The portal returned no PipeWire window target.".into());
    }
    Ok(Target::Node(node))
}

fn token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "frameskald_{}_{}_{}",
        std::process::id(),
        clock,
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn sender_segment(conn: &Connection) -> AppResult<String> {
    Ok(conn
        .unique_name()
        .ok_or("The session bus supplied no sender.")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_"))
}

async fn request<B>(
    conn: &Connection,
    portal: &Proxy<'_>,
    token: String,
    method: &str,
    body: impl FnOnce(String) -> B,
) -> AppResult<Reply>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let sender = sender_segment(conn)?;
    let path = format!("{PATH}/request/{sender}/{token}");

    // Subscribe before sending the call so a quick response cannot be missed.
    let response = Proxy::new(conn, SERVICE, path.as_str(), REQUEST).await?;
    let mut signals = response.receive_signal("Response").await?;
    let actual: OwnedObjectPath = portal.call(method, &body(token)).await?;
    if actual.as_str() != path {
        return Err("The desktop portal returned an unexpected request path.".into());
    }
    let message = signals
        .next()
        .await
        .ok_or("The desktop portal disconnected.")?;
    let (code, result): (u32, Reply) = message.body().deserialize()?;
    match code {
        0 => Ok(result),
        1 => Err("The window request was canceled.".into()),
        _ => Err("The desktop portal declined the window request.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(node: u32, kind: Option<u32>) -> (u32, Reply) {
        (
            node,
            kind.map(|kind| HashMap::from([("source_type".into(), kind.into())]))
                .unwrap_or_default(),
        )
    }

    #[test]
    fn only_single_window_is_accepted() {
        assert!(matches!(
            verify_window(vec![stream(37, Some(2))]),
            Ok(Target::Node(37))
        ));
        for kind in [None, Some(0), Some(1), Some(3), Some(4), Some(16)] {
            assert!(verify_window(vec![stream(37, kind)]).is_err());
        }
        assert!(verify_window(vec![stream(37, Some(2)), stream(38, Some(2))]).is_err());
        assert!(verify_window(vec![]).is_err());
        assert!(verify_window(vec![stream(0, Some(2))]).is_err());
    }

    #[test]
    fn serial_precedes_id_when_supplied() {
        let mut entry = stream(0, Some(2));
        entry.1.insert("pipewire-serial".into(), 3094u64.into());
        assert!(matches!(
            verify_window(vec![entry]),
            Ok(Target::Serial(3094))
        ));
    }

    #[test]
    fn tokens_are_unique_and_dbus_path_safe() {
        let a = token();
        let b = token();
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'));
    }
}
