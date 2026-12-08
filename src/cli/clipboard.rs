use anyhow::{Context, Result, bail};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn pipe(program: &str, args: &[&str], data: &[u8]) -> Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .context("clipboard stdin unavailable")?
        .write_all(data);
    let status = child.wait()?;
    written?;
    if !status.success() {
        bail!("{program} could not write the clipboard");
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn copy(text: &str) -> Result<()> {
    // clip.exe accepts UTF-16LE; the BOM disambiguates ASCII-only input.
    let data: Vec<u8> = std::iter::once(0xfeff)
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let system = std::env::var_os("SystemRoot").context("SystemRoot unavailable")?;
    let program = std::path::Path::new(&system)
        .join("System32")
        .join("clip.exe");
    pipe(
        program
            .to_str()
            .context("Invalid clipboard executable path")?,
        &[],
        &data,
    )
}

#[cfg(target_os = "macos")]
pub(super) fn copy(text: &str) -> Result<()> {
    pipe("/usr/bin/pbcopy", &[], text.as_bytes())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn copy(text: &str) -> Result<()> {
    use base64::Engine;
    use std::io::{self, IsTerminal};
    for (program, args) in [
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
        ("xsel", &["--clipboard", "--input"][..]),
    ] {
        if pipe(program, args, text.as_bytes()).is_ok() {
            return Ok(());
        }
    }
    if !io::stdout().is_terminal() {
        bail!("No clipboard helper or interactive terminal available");
    }
    let data = base64::engine::general_purpose::STANDARD.encode(text);
    let mut stdout = io::stdout().lock();
    write!(stdout, "\x1b]52;c;{data}\x07")?;
    stdout.flush()?;
    Ok(())
}
