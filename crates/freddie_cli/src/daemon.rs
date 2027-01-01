//! The hidden `daemon` verb runs the daemon in this process.

use std::io::{self, Write};
use std::process::ExitCode;

use freddie_single_instance::LockError;
use tracing::{error, info};

use crate::log_file::{claim_daemon, log_file};
use crate::verb::DaemonVerbArgs;
use crate::{App, Instance};

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum Startup {
    Acquired,
    AlreadyRunning,
    Failed(String),
}

impl Startup {
    pub(crate) fn send(&self) -> io::Result<()> {
        let mut pipe = io::stdout().lock();
        serde_json::to_writer(&mut pipe, self)?;
        pipe.write_all(b"\n")?;
        pipe.flush()
    }
}

pub(crate) fn run_in_foreground<TApp: App>(
    instance: &Instance,
    args: &DaemonVerbArgs<TApp::Id, TApp::DaemonArgs>,
    context: TApp::Context,
) -> ExitCode {
    info!(path = %instance.log_file().display(), "logging");
    let path = instance.lock_file();
    if let Some(expected) = &args.startup_lock
        && expected != path
    {
        let message = format!(
            "the daemon resolved {} instead of {}",
            path.display(),
            expected.display()
        );
        error!("{message}");
        let _ = Startup::Failed(message).send();
        return ExitCode::FAILURE;
    }
    let claim = claim_daemon(&log_file(instance));
    if args.startup_lock.is_some() {
        let reply = match &claim {
            Ok(_) => Startup::Acquired,
            Err(LockError::AlreadyRunning(_)) => Startup::AlreadyRunning,
            Err(error) => Startup::Failed(error.to_string()),
        };
        if let Err(error) = reply.send() {
            error!(%error, "could not report startup to the parent");
            return ExitCode::FAILURE;
        }
    }
    match claim {
        Ok(_held) => {
            TApp::run_daemon(context, &args.id, &args.app);
            ExitCode::SUCCESS
        }
        Err(LockError::AlreadyRunning(_)) => {
            info!(daemon = instance.display_name(), "already running");
            ExitCode::SUCCESS
        }
        Err(error) => {
            error!(daemon = instance.display_name(), %error, "could not acquire the instance");
            ExitCode::FAILURE
        }
    }
}
