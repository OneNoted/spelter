//! Select a container runtime once for a disposable cluster. A daemon can
//! become unavailable after cluster creation. Never switch during cleanup.
use std::{env, process::Stdio, time::Duration};

use spelter::{Result, ResultExt, bail};
use tokio::{process::Command, time::timeout};

use crate::Kubernetes;

pub(crate) const PROVIDER: &str = "KIND_EXPERIMENTAL_PROVIDER";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Kind(&'static str);

impl Kind {
    const DOCKER: Self = Self("docker");
    const PODMAN: Self = Self("podman");

    fn configured() -> Result<Option<Self>> {
        match env::var(PROVIDER).as_deref() {
            Ok("docker") => Ok(Some(Self::DOCKER)),
            Ok("podman") => Ok(Some(Self::PODMAN)),
            Ok("nerdctl") => Ok(Some(Self("nerdctl"))),
            Err(env::VarError::NotPresent) => Ok(None),
            _ => bail!("Set {PROVIDER} to docker, podman or nerdctl"),
        }
    }

    pub(crate) async fn dev() -> Result<Self> {
        Command::new("kind").arg("version").output().await.context(
            "Could not start kind. Install kind and run cargo spelter doctor kubernetes",
        )?;
        Self::choose(Self::configured()?, Self::available).await
    }

    async fn choose(
        explicit: Option<Self>,
        mut available: impl AsyncFnMut(Self) -> bool,
    ) -> Result<Self> {
        if let Some(runtime) = explicit {
            if available(runtime).await {
                return Ok(runtime);
            }
            bail!("Cannot use {PROVIDER}={0}. Check `{0} info`.", runtime.0);
        }
        for runtime in [Self::DOCKER, Self::PODMAN] {
            if available(runtime).await {
                return Ok(runtime);
            }
        }
        bail!("Start Docker or Podman for Kubernetes dev. Check `docker info` or `podman info`.")
    }

    async fn available(self) -> bool {
        let mut cmd = self.runtime();
        cmd.arg("info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        timeout(Duration::from_secs(5), cmd.status())
            .await
            .is_ok_and(|status| status.is_ok_and(|s| s.success()))
    }

    pub(crate) fn runtime(self) -> Command {
        Command::new(self.0)
    }

    pub(crate) fn configure(self, cmd: &mut Command) {
        cmd.env(PROVIDER, self.0);
    }

    pub(crate) fn command(self) -> Command {
        let mut cmd = Command::new("kind");
        self.configure(&mut cmd);
        cmd
    }

    pub(crate) fn create(self) -> Command {
        if cfg!(target_os = "linux")
            && self == Self::PODMAN
            && env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
        {
            let mut cmd = Command::new("systemd-run");
            cmd.args(["--user", "--scope", "-p", "Delegate=yes", "--quiet", "kind"]);
            self.configure(&mut cmd);
            cmd
        } else {
            self.command()
        }
    }
}

impl Kubernetes {
    pub(crate) fn kind(&self) -> Result<Kind> {
        match self.dev_kind {
            Some(kind) => Ok(kind),
            None => Ok(Kind::configured()?.unwrap_or(Kind::DOCKER)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dev_selects_a_working_runtime_only_when_no_choice_was_made() {
        let mut attempts = Vec::new();
        let kind = Kind::choose(None, async |kind| {
            attempts.push(kind);
            kind == Kind::PODMAN
        })
        .await
        .unwrap();
        assert_eq!(attempts, [Kind::DOCKER, Kind::PODMAN]);
        assert_eq!(kind, Kind::PODMAN);
        assert_eq!(kind.runtime().as_std().get_program(), "podman");
        assert!(
            kind.command()
                .as_std()
                .get_envs()
                .any(|(key, value)| { key == PROVIDER && value == Some("podman".as_ref()) })
        );

        attempts.clear();
        let error = Kind::choose(Some(Kind::DOCKER), async |kind| {
            attempts.push(kind);
            kind == Kind::PODMAN
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, [Kind::DOCKER]);
        assert!(error.to_string().contains("docker info"));

        assert_eq!(
            Kind::choose(None, async |_| true).await.unwrap(),
            Kind::DOCKER
        );
        assert_eq!(
            Kind::choose(Some(Kind::PODMAN), async |_| true)
                .await
                .unwrap(),
            Kind::PODMAN
        );
        assert!(Kind::choose(None, async |_| false).await.is_err());
    }
}
