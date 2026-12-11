//! The screen stream a Linux recording records: asked from the desktop's ScreenCast portal. The
//! portal shows its picker the first time; its restore token, kept in its own file beside the
//! configuration, lets later recordings start without it. The portal session stays open on its
//! own thread until the recording's stream is dropped.
use crate::video::controller::SCREEN_SHARE_STAGE;
use flinch_video_engine::{EngineError, ErrorKind};
use futures_util::StreamExt;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::time::Duration;

type EndedHandler = Box<dyn Fn() + Send + Sync>;
/// Called when the desktop ends a screen share, so the recording stops and is saved.
static ENDED: std::sync::OnceLock<EndedHandler> = std::sync::OnceLock::new();

/// Sets what a screen share ended by the desktop does; the app sets it once at startup.
pub(crate) fn set_ended_handler(handler: impl Fn() + Send + Sync + 'static) {
  if ENDED.set(Box::new(handler)).is_err() {
    tracing::warn!("Screen share end handler was already set");
  }
}

fn screen_share_ended() {
  match ENDED.get() {
    Some(handler) => handler(),
    None => tracing::warn!("A screen share ended with no handler to stop the recording"),
  }
}

/// How long the user has to answer the portal's picker.
const PICKER_TIMEOUT: Duration = Duration::from_secs(120);
/// The restore token's file in the configuration folder.
const TOKEN_FILE: &str = "screencast-token";

/// An open screen stream: the PipeWire connection, the stream's node, the screen's size and
/// what the user shared (KDE's picker also offers a new virtual output).
pub(crate) struct ScreenStream {
  pub remote: OwnedFd,
  pub node: u32,
  pub size: Option<(i32, i32)>,
  pub source_type: Option<ashpd::desktop::screencast::SourceType>,
  /// Dropping it ends the portal session.
  _close: tokio::sync::oneshot::Sender<()>,
}

fn portal_error(error: impl std::fmt::Display) -> EngineError {
  EngineError::new(ErrorKind::Capability, SCREEN_SHARE_STAGE, error.to_string())
}

fn token_path() -> Option<PathBuf> {
  let config = crate::config::Config::config_file().ok()?;
  Some(config.parent()?.join(TOKEN_FILE))
}

fn read_token() -> Option<String> {
  let token = std::fs::read_to_string(token_path()?).ok()?;
  let token = token.trim();
  (!token.is_empty() && token.len() <= 256).then(|| token.to_owned())
}

fn write_token(token: &str) {
  let Some(path) = token_path() else {
    return;
  };
  if let Err(error) = std::fs::write(&path, token) {
    tracing::warn!(%error, path = %path.display(), "Screen portal token not saved");
  }
}

/// Forgets the saved share, so the portal shows its picker at the next request.
pub(crate) fn forget_token() -> Result<(), String> {
  match token_path() {
    Some(path) => remove_token(&path),
    None => Ok(()),
  }
}

/// Removes a saved token; one that is already gone is forgotten too.
fn remove_token(path: &std::path::Path) -> Result<(), String> {
  match std::fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(error) => {
      tracing::warn!(%error, path = %path.display(), "Screen portal token not removed");
      Err(format!("Cannot remove {}: {error}", path.display()))
    },
  }
}

/// Asks the portal for one monitor's stream with the cursor drawn in or hidden. Blocks until the
/// user answers the picker, when it shows.
pub(crate) fn request(cursor: bool) -> Result<ScreenStream, EngineError> {
  let (answer, answered) = std::sync::mpsc::sync_channel(1);
  let (close, mut closed) = tokio::sync::oneshot::channel::<()>();
  let token = read_token();
  tracing::info!(
    saved_share = token.is_some(),
    "Asking the desktop to share the screen"
  );
  std::thread::Builder::new()
    .name("screen portal session".into())
    .spawn(move || {
      let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
      {
        Ok(runtime) => runtime,
        Err(error) => {
          let _ = answer.send(Err(portal_error(error)));
          return;
        },
      };
      runtime.block_on(async move {
        let retry = token.is_some();
        let opened = match tokio::time::timeout(PICKER_TIMEOUT, open(cursor, token)).await {
          // A token another desktop's portal saved (one account on KDE and Sway) is refused
          // rather than ignored: asked again without it, the portal shows its picker.
          Ok(Err(error)) if retry && !matches!(error.kind, ErrorKind::Cancelled) => {
            tracing::info!(error = %error.reason, "Screen portal refused its saved token");
            tokio::time::timeout(PICKER_TIMEOUT, open(cursor, None)).await
          },
          opened => opened,
        };
        match opened {
          Ok(Ok((proxy, session, stream))) => {
            // The desktop closes the session when the user stops sharing (GNOME's top bar).
            let ended = session.receive_closed().await;
            if answer.send(Ok(stream)).is_err() {
              return;
            }
            match ended {
              Ok(mut ended) => {
                tokio::select! {
                  // The recording dropped its stream (or this side is dropped).
                  _ = &mut closed => {},
                  Some(_) = ended.next() => {
                    tracing::info!("The desktop stopped sharing the screen");
                    screen_share_ended();
                    // Held until the recording has stopped and dropped its stream.
                    let _ = closed.await;
                    return;
                  },
                }
              },
              Err(error) => {
                tracing::debug!(%error, "Screen portal close signal unavailable");
                let _ = closed.await;
              },
            }
            if let Err(error) = session.close().await {
              tracing::debug!(%error, "Screen portal session close");
            }
            drop(proxy);
          },
          Ok(Err(error)) => {
            let _ = answer.send(Err(error));
          },
          Err(_) => {
            let _ = answer.send(Err(EngineError::new(
              ErrorKind::Timeout,
              SCREEN_SHARE_STAGE,
              "The screen sharing picker was not answered in time",
            )));
          },
        }
      });
    })
    .map_err(|e| EngineError::io("screen portal thread", e))?;
  let (remote, node, size, source_type) = answered
    .recv()
    .map_err(|_| portal_error("The screen portal thread ended"))??;
  Ok(ScreenStream {
    remote,
    node,
    size,
    source_type,
    _close: close,
  })
}

type Opened = (
  ashpd::desktop::screencast::Screencast,
  ashpd::desktop::Session<ashpd::desktop::screencast::Screencast>,
  (
    OwnedFd,
    u32,
    Option<(i32, i32)>,
    Option<ashpd::desktop::screencast::SourceType>,
  ),
);

async fn open(cursor: bool, token: Option<String>) -> Result<Opened, EngineError> {
  use ashpd::desktop::{
    PersistMode, ResponseError,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
  };
  // A private connection per recording: a shared one would belong to an ended runtime.
  let connection = crate::app::desktop_entry::portal_connection()
    .await
    .map_err(portal_error)?;
  let proxy = Screencast::with_connection(connection)
    .await
    .map_err(portal_error)?;
  let session = proxy
    .create_session(Default::default())
    .await
    .map_err(portal_error)?;
  proxy
    .select_sources(
      &session,
      SelectSourcesOptions::default()
        .set_cursor_mode(if cursor {
          CursorMode::EMBEDDED
        } else {
          CursorMode::HIDDEN
        })
        .set_sources(SourceType::MONITOR)
        .set_multiple(false)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token.as_deref()),
    )
    .await
    .map_err(portal_error)?;
  let streams = match proxy
    .start(&session, None, Default::default())
    .await
    .map_err(portal_error)?
    .response()
  {
    Ok(streams) => streams,
    Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
      return Err(EngineError::new(
        ErrorKind::Cancelled,
        SCREEN_SHARE_STAGE,
        "Screen sharing was not allowed",
      ));
    },
    Err(error) => return Err(portal_error(error)),
  };
  match streams.restore_token() {
    Some(token) => write_token(token),
    None => tracing::info!("The desktop gave no saved share; it may ask again next time"),
  }
  let stream = streams
    .streams()
    .first()
    .ok_or_else(|| portal_error("The portal shared no screen"))?;
  let (node, size, source_type) = (
    stream.pipe_wire_node_id(),
    stream.size(),
    stream.source_type(),
  );
  let remote = proxy
    .open_pipe_wire_remote(&session, Default::default())
    .await
    .map_err(portal_error)?;
  Ok((proxy, session, (remote, node, size, source_type)))
}

#[cfg(test)]
mod tests {
  use super::remove_token;

  #[test]
  fn forgetting_removes_the_token_and_accepts_a_missing_one() {
    let folder = tempfile::tempdir().expect("temp dir");
    let token = folder.path().join("screencast-token");
    std::fs::write(&token, "saved").expect("token");
    assert_eq!(remove_token(&token), Ok(()));
    assert!(!token.exists());
    assert_eq!(remove_token(&token), Ok(()));
  }

  #[test]
  fn a_token_that_cannot_be_removed_is_an_error() {
    let folder = tempfile::tempdir().expect("temp dir");
    // A directory is not removed as a file.
    let error = remove_token(folder.path()).expect_err("a directory is not a token file");
    assert!(error.contains("Cannot remove"), "{error}");
  }
}
