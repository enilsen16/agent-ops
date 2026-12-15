use anyhow::Result;
use std::{
    io::{Read, Seek, Write},
    os::unix::process::CommandExt,
    process::{Command, Output},
    time::Duration,
};
use tempfile::tempfile;
use wait_timeout::ChildExt;

// Anonymous files avoid pipe backpressure, even when an adapter never reads its input.
pub fn invoke(cmd: &mut Command, input: &[u8], seconds: u64) -> Result<Option<Output>> {
    let mut stdin = tempfile()?;
    stdin.write_all(input)?;
    stdin.rewind()?;
    let mut stdout = tempfile()?;
    let mut stderr = tempfile()?;
    let mut child = cmd
        .process_group(0)
        .stdin(stdin)
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let Some(status) = child.wait_timeout(Duration::from_secs(seconds))? else {
        // SAFETY: the unreaped child leads its own process group. Kill descendants too.
        unsafe {
            libc::killpg(child.id() as i32, libc::SIGKILL);
        }
        child.wait()?;
        return Ok(None);
    };
    let mut out = Output {
        status,
        stdout: vec![],
        stderr: vec![],
    };
    stdout.rewind()?;
    stderr.rewind()?;
    stdout.read_to_end(&mut out.stdout)?;
    stderr.read_to_end(&mut out.stderr)?;
    Ok(Some(out))
}
