//! Processes in a browser: there are none. `Child::spawn` fails, as `crate::command`'s does
//! there, so that code which starts process trees compiles for the web client.

use anyhow::{Result, anyhow};
use std::process::Stdio;

pub struct Child {
    process: crate::command::Child,
}

impl std::ops::Deref for Child {
    type Target = crate::command::Child;

    fn deref(&self) -> &Self::Target {
        &self.process
    }
}

impl std::ops::DerefMut for Child {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.process
    }
}

impl Child {
    pub fn spawn(
        command: std::process::Command,
        _stdin: Stdio,
        _stdout: Stdio,
        _stderr: Stdio,
    ) -> Result<Self> {
        Err(anyhow!(
            "cannot run {:?} in the browser",
            command.get_program()
        ))
    }

    pub async fn output(self) -> Result<std::process::Output> {
        Ok(self.process.output().await?)
    }

    pub fn kill(&mut self) -> Result<()> {
        Ok(self.process.kill()?)
    }
}
