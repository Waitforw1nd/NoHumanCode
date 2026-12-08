//! Drive a real Unix pseudoterminal in a child process, including external SIGINT.
use super::*;
use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MODE: &str = "CODA_TEST_LINE_EDITOR_PTY_MODE";

#[test]
fn unix_pty_fixture() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    match mode.as_str() {
        "keys" => assert_eq!(
            rt.block_on(read("> ")).unwrap().as_deref(),
            Some("/rename 中文")
        ),
        "picker" => assert_eq!(
            rt.block_on(select(vec!["One".into(), "Two".into()]))
                .unwrap(),
            Some(1)
        ),
        "picker-signal" => assert_eq!(
            rt.block_on(select(vec!["One".into(), "Two".into()]))
                .unwrap(),
            None
        ),
        _ => assert_eq!(rt.block_on(read("> ")).unwrap(), None),
    }
}

struct TestChild(Child);
impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn termios(slave: &File) -> libc::termios {
    unsafe {
        let mut value = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut value), 0);
        value
    }
}

fn wait_for_draft(master: &mut File, deadline: Instant) {
    let mut displayed = Vec::new();
    let mut buffer = [0; 4096];
    let mut poll = libc::pollfd {
        fd: master.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while !displayed.windows(3).any(|w| w == b"abc") {
        assert!(Instant::now() < deadline, "child did not display draft");
        if unsafe { libc::poll(&mut poll, 1, 100) } > 0 {
            let n = master.read(&mut buffer).unwrap();
            assert!(n > 0);
            displayed.extend_from_slice(&buffer[..n]);
        }
    }
}

#[test]
fn unix_pseudoterminal_restores_settings_on_signals_and_keyboard_exit() {
    for mode in [
        "signal",
        "draft-signal",
        "partial",
        "picker-signal",
        "ctrl-c",
        "ctrl-d",
        "keys",
        "picker",
    ] {
        let (mut master_fd, mut slave_fd) = (-1, -1);
        let (mut master, slave) = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            size.ws_col = 120;
            size.ws_row = 30;
            assert_eq!(
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size
                ),
                0
            );
            (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd))
        };
        let before = termios(&slave);
        let mut child = TestChild(
            Command::new(std::env::current_exe().unwrap())
                .args(["unix_pty_fixture", "--nocapture", "--test-threads=1"])
                .env(MODE, mode)
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while termios(&slave).c_lflag & libc::ICANON != 0 {
            assert!(
                Instant::now() < deadline,
                "child failed to enter raw mode: {mode}"
            );
            assert!(child.0.try_wait().unwrap().is_none(), "early exit: {mode}");
            thread::sleep(Duration::from_millis(5));
        }
        match mode {
            "signal" | "draft-signal" | "partial" | "picker-signal" => {
                if mode == "draft-signal" {
                    master.write_all(b"abc").unwrap();
                    wait_for_draft(&mut master, deadline);
                }
                if mode == "partial" {
                    master.write_all(&[0xe4]).unwrap();
                }
                assert_eq!(
                    unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
                    0
                );
            }
            "keys" => master.write_all("/re\x1b[B\r中文\r".as_bytes()).unwrap(),
            "picker" => master.write_all(b"\x1b[B\r").unwrap(),
            "ctrl-c" => master.write_all(&[3]).unwrap(),
            "ctrl-d" => master.write_all(&[4]).unwrap(),
            _ => unreachable!(),
        }
        let status = loop {
            if let Some(s) = child.0.try_wait().unwrap() {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "terminal reader did not wake: {mode}"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(status.success(), "child failed: {mode}");
        let after = termios(&slave);
        assert_eq!(after.c_lflag, before.c_lflag, "{mode}");
        assert_eq!(after.c_iflag, before.c_iflag, "{mode}");
        assert_eq!(after.c_cc, before.c_cc, "{mode}");
    }
}
