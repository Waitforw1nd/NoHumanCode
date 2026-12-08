//! Small terminal editor for slash completion and interactive session selection.
use super::slash_commands::{self, SlashCommandSpec};
use std::io::{self, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Char(char),
    Left,
    Right,
    Home,
    End,
    Delete,
    Backspace,
    Up,
    Down,
    Tab,
    Enter,
    Escape,
    Interrupt,
    CtrlD,
    Closed,
    Ignore,
}

#[derive(Default)]
struct Input {
    chars: Vec<char>,
    cursor: usize,
    selected: usize,
    hidden: bool,
}

enum Action {
    Edit,
    Submit,
    Exit,
}

impl Input {
    fn value(&self) -> String {
        self.chars.iter().collect()
    }
    fn choices(&self) -> Vec<&'static SlashCommandSpec> {
        if self.hidden {
            Vec::new()
        } else {
            slash_commands::matching(&self.value())
        }
    }
    fn change(&mut self) {
        self.selected = 0;
        self.hidden = false;
    }
    fn apply(&mut self, key: Key) -> Action {
        match key {
            Key::Char(ch) => {
                self.chars.insert(self.cursor, ch);
                self.cursor += 1;
                self.change();
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.chars.remove(self.cursor);
                self.change();
            }
            Key::Delete if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
                self.change();
            }
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.chars.len()),
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = self.chars.len(),
            Key::Escape => self.hidden = true,
            Key::Interrupt | Key::Closed => return Action::Exit,
            Key::CtrlD if self.chars.is_empty() => return Action::Exit,
            Key::CtrlD if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
                self.change();
            }
            Key::Up | Key::Down => {
                let n = self.choices().len();
                if n > 0 {
                    self.selected = match key {
                        Key::Up => (self.selected + n - 1) % n,
                        _ => (self.selected + 1) % n,
                    };
                }
            }
            Key::Enter | Key::Tab => {
                if let Some(spec) = self.choices().get(self.selected) {
                    self.chars = format!("/{}", spec.name).chars().collect();
                    if key == Key::Enter && !spec.requires_args {
                        self.cursor = self.chars.len();
                        return Action::Submit;
                    }
                    self.chars.push(' ');
                    self.cursor = self.chars.len();
                    self.change();
                } else if key == Key::Enter {
                    return Action::Submit;
                }
            }
            _ => {}
        }
        Action::Edit
    }
}

fn cell_width(c: char) -> usize {
    match c as u32 {
        0x0300..=0x036f | 0x200b..=0x200f | 0xfe00..=0xfe0f | 0x1f3fb..=0x1f3ff => 0,
        0x1100..=0x115f
        | 0x2e80..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe10..=0xfe6f
        | 0xff01..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

fn clip(text: impl Iterator<Item = char>, width: usize) -> String {
    let mut cells = 0;
    text.take_while(|&ch| {
        cells += cell_width(ch);
        cells <= width
    })
    .collect()
}

fn draw(prompt: &str, input: &Input, show_choices: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let cols = terminal::columns().saturating_sub(1).max(1);
    let prompt = clip(prompt.chars(), cols.saturating_sub(1));
    let prompt_cells = prompt.chars().map(cell_width).sum::<usize>();
    let room = cols - prompt_cells;
    let mut left = input.cursor;
    let mut offset = 0;
    while left > 0 && offset + cell_width(input.chars[left - 1]) < room {
        left -= 1;
        offset += cell_width(input.chars[left]);
    }
    let visible = clip(input.chars[left..].iter().copied(), room);
    write!(out, "\r\x1b[J\x1b[1;32m{prompt}\x1b[0m{visible}")?;
    let choices = if show_choices {
        input.choices()
    } else {
        Vec::new()
    };
    for (i, cmd) in choices.iter().enumerate() {
        let line = clip(
            format!("  {}  {}", cmd.usage, cmd.description).chars(),
            cols,
        );
        write!(
            out,
            "\r\n{}{}\x1b[0m",
            if input.selected == i { "\x1b[7m" } else { "" },
            line
        )?;
    }
    if !choices.is_empty() {
        write!(out, "\x1b[{}A", choices.len())?;
    }
    write!(out, "\r")?;
    let offset = prompt_cells + offset;
    if offset > 0 {
        write!(out, "\x1b[{offset}C")?;
    }
    out.flush()
}

async fn run_terminal<T: Send + 'static>(
    run: impl FnOnce(terminal::Raw) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    #[cfg(unix)]
    let (sender, wake) = std::os::unix::net::UnixStream::pair()?;
    #[cfg(unix)]
    let mut interrupts = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let work = tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        let raw = terminal::Raw::new(wake)?;
        #[cfg(windows)]
        let raw = terminal::Raw::new()?;
        run(raw)
    });
    #[cfg(unix)]
    let completed = {
        let mut work = work;
        tokio::select! {
            result = &mut work => result,
            _ = interrupts.recv() => {
                // Wake the blocking read, even midway through UTF-8 or a key sequence.
                // Joining guarantees Drop has restored termios before returning to the shell.
                drop(sender);
                work.await
            }
        }
    };
    #[cfg(windows)]
    let completed = work.await;
    completed.map_err(io::Error::other)?
}

pub(super) async fn read(prompt: &'static str) -> io::Result<Option<String>> {
    run_terminal(move |raw| read_line(prompt, raw)).await
}

fn read_line(prompt: &str, mut raw: terminal::Raw) -> io::Result<Option<String>> {
    let mut lines = Vec::new();
    let mut input = Input::default();
    loop {
        let label = if lines.is_empty() { prompt } else { "... " };
        draw(label, &input, lines.is_empty())?;
        if !lines.is_empty() {
            input.hidden = true;
        }
        match input.apply(raw.key()?) {
            Action::Edit => continue,
            result => {
                draw(label, &input, false)?;
                print!("\r\n");
                io::stdout().flush()?;
                if matches!(result, Action::Exit) {
                    return Ok(None);
                }
                let value = input.value();
                if let Some(line) = value.strip_suffix('\\') {
                    lines.push(line.to_owned());
                    input = Input::default();
                } else {
                    lines.push(value);
                    return Ok(Some(lines.join("\n")));
                }
            }
        }
    }
}

pub(super) async fn select(labels: Vec<String>) -> io::Result<Option<usize>> {
    run_terminal(move |raw| select_label(&labels, raw)).await
}

fn select_label(labels: &[String], mut raw: terminal::Raw) -> io::Result<Option<usize>> {
    let mut active = 0usize;
    let mut digits = String::new();
    let mut out = io::stdout().lock();
    loop {
        let rows = labels.len().min(8);
        let start = (active / rows * rows).min(labels.len() - rows);
        let cols = terminal::columns().saturating_sub(1);
        write!(
            out,
            "\r\x1b[J{}",
            clip(
                format!("选择会话 ↑/↓ 或输入序号并回车，Esc 取消  {digits}").chars(),
                cols
            )
        )?;
        for (index, label) in labels.iter().enumerate().skip(start).take(rows) {
            let row = clip(format!("  {}. {}", index + 1, label).chars(), cols);
            write!(
                out,
                "\r\n{}{}\x1b[0m",
                if index == active { "\x1b[7m" } else { "" },
                row
            )?;
        }
        write!(out, "\x1b[{rows}A\r")?;
        out.flush()?;
        match raw.key()? {
            Key::Up => {
                active = (active + labels.len() - 1) % labels.len();
                digits.clear();
            }
            Key::Down => {
                active = (active + 1) % labels.len();
                digits.clear();
            }
            Key::Char(ch) if ch.is_ascii_digit() => {
                digits.push(ch);
                match digits.parse::<usize>() {
                    Ok(n) if (1..=labels.len()).contains(&n) => active = n - 1,
                    _ => {
                        digits.pop();
                    }
                }
            }
            Key::Backspace => {
                digits.pop();
                if let Ok(n) = digits.parse::<usize>() {
                    active = n - 1;
                }
            }
            key @ (Key::Escape | Key::Interrupt | Key::Closed | Key::CtrlD | Key::Enter) => {
                write!(out, "\r\x1b[J")?;
                out.flush()?;
                return Ok((key == Key::Enter).then_some(active));
            }
            _ => {}
        }
    }
}

fn character(ch: char) -> Key {
    match ch {
        '\x03' => Key::Interrupt,
        '\x04' => Key::CtrlD,
        '\r' | '\n' => Key::Enter,
        '\x08' | '\x7f' => Key::Backspace,
        '\t' => Key::Tab,
        '\x1b' => Key::Escape,
        ch if !ch.is_control() => Key::Char(ch),
        _ => Key::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str) -> Input {
        let mut input = Input::default();
        for ch in text.chars() {
            input.apply(Key::Char(ch));
        }
        input
    }

    #[test]
    fn completion_respects_rank_arguments_and_selection() {
        let mut i = input("/re");
        assert_eq!(i.choices()[0].name, "resume");
        assert!(i.choices()[0].usage.contains("[id|title]"));
        i.apply(Key::Down);
        assert_eq!(i.choices()[i.selected].name, "rename");
        assert!(matches!(i.apply(Key::Enter), Action::Edit));
        assert_eq!(i.value(), "/rename ");
        assert!(i.choices().is_empty());
        let mut a = input("/q");
        assert!(matches!(a.apply(Key::Enter), Action::Submit));
        assert_eq!(a.value(), "/exit");
        assert_eq!(input("/").choices().len(), 8);
        assert_eq!(input("/su").choices()[0].name, "resume");
    }

    #[test]
    fn closed_input_exits_with_a_draft_while_ctrl_d_is_an_editing_key() {
        let mut i = input("abc");
        assert!(matches!(i.apply(Key::CtrlD), Action::Edit));
        i.apply(Key::Home);
        assert!(matches!(i.apply(Key::CtrlD), Action::Edit));
        assert_eq!(i.value(), "bc");
        assert!(matches!(i.apply(Key::Closed), Action::Exit));
    }

    #[test]
    fn editor_handles_unicode_tab_and_escape() {
        let mut i = input("/mo");
        i.apply(Key::Tab);
        assert_eq!(i.value(), "/model ");
        i.apply(Key::Char('中'));
        i.apply(Key::Left);
        i.apply(Key::Char('文'));
        assert_eq!(i.value(), "/model 文中");
        let mut custom = input("/res");
        custom.apply(Key::Escape);
        assert!(custom.choices().is_empty());
        assert!(matches!(custom.apply(Key::Enter), Action::Submit));
        assert_eq!(custom.value(), "/res");
    }
}

#[cfg(all(test, unix))]
#[path = "line_editor_unix_tests.rs"]
mod unix_pty;

#[cfg(unix)]
mod terminal {
    use super::*;
    use std::os::{fd::AsRawFd, unix::net::UnixStream};
    pub(super) struct Raw {
        saved: libc::termios,
        wake: UnixStream,
    }
    impl Raw {
        pub(super) fn new(wake: UnixStream) -> io::Result<Self> {
            unsafe {
                let mut old = std::mem::zeroed();
                if libc::tcgetattr(0, &mut old) != 0 {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                let mut mode = old;
                mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
                mode.c_iflag &= !(libc::IXON | libc::ICRNL);
                mode.c_cc[libc::VMIN] = 1;
                mode.c_cc[libc::VTIME] = 0;
                if libc::tcsetattr(0, libc::TCSANOW, &mode) != 0 {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                Ok(Self { saved: old, wake })
            }
        }
        pub(super) fn key(&mut self) -> io::Result<Key> {
            let Some(first) = self.byte()? else {
                return Ok(Key::Closed);
            };
            if first == 27 {
                if !self.input_ready(60)? {
                    return Ok(Key::Escape);
                }
                if !matches!(self.byte()?, Some(b'[' | b'O')) {
                    return Ok(Key::Escape);
                }
                let mut seq = Vec::new();
                while seq.len() < 12 {
                    let Some(b) = self.byte()? else { break };
                    seq.push(b);
                    if (0x40..=0x7e).contains(&b) {
                        break;
                    }
                }
                return Ok(match seq.as_slice() {
                    b"A" => Key::Up,
                    b"B" => Key::Down,
                    b"C" => Key::Right,
                    b"D" => Key::Left,
                    b"H" | b"1~" => Key::Home,
                    b"F" | b"4~" => Key::End,
                    b"3~" => Key::Delete,
                    _ => Key::Ignore,
                });
            }
            let n = match first {
                0..=127 => return Ok(character(first as char)),
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return Ok(Key::Ignore),
            };
            let mut buf = [first; 4];
            for b in &mut buf[1..n] {
                let Some(next) = self.byte()? else {
                    return Ok(Key::Closed);
                };
                *b = next;
            }
            Ok(std::str::from_utf8(&buf[..n])
                .ok()
                .and_then(|s| s.chars().next())
                .map(character)
                .unwrap_or(Key::Ignore))
        }
    }
    impl Raw {
        fn input_ready(&self, timeout: libc::c_int) -> io::Result<bool> {
            let mut fds = [
                libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                let result = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
                if result >= 0 {
                    return Ok(result > 0 && fds[1].revents == 0 && fds[0].revents != 0);
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }

        fn byte(&self) -> io::Result<Option<u8>> {
            let mut b = 0u8;
            loop {
                if !self.input_ready(-1)? {
                    return Ok(None);
                }
                match unsafe { libc::read(0, (&mut b as *mut u8).cast(), 1) } {
                    1 => return Ok(Some(b)),
                    0 => return Ok(None),
                    _ => {
                        let e = io::Error::last_os_error();
                        if e.kind() != io::ErrorKind::Interrupted {
                            return Err(e);
                        }
                    }
                }
            }
        }
    }
    impl Drop for Raw {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.saved);
            }
        }
    }
    pub(super) fn columns() -> usize {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
            size.ws_col.into()
        } else {
            80
        }
    }
}

#[cfg(windows)]
mod terminal {
    use super::*;
    use windows_sys::Win32::{Foundation::HANDLE, System::Console::*};
    pub(super) struct Raw {
        handle: HANDLE,
        saved: u32,
        high: Option<u16>,
        repeats: u16,
        repeated_key: Key,
    }
    impl Raw {
        pub(super) fn new() -> io::Result<Self> {
            unsafe {
                let handle = GetStdHandle(STD_INPUT_HANDLE);
                let mut saved = 0;
                if GetConsoleMode(handle, &mut saved) == 0 {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                let mode = (saved | ENABLE_EXTENDED_FLAGS)
                    & !(ENABLE_ECHO_INPUT
                        | ENABLE_LINE_INPUT
                        | ENABLE_PROCESSED_INPUT
                        | ENABLE_QUICK_EDIT_MODE);
                if SetConsoleMode(handle, mode) == 0 {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                Ok(Self {
                    handle,
                    saved,
                    high: None,
                    repeats: 0,
                    repeated_key: Key::Ignore,
                })
            }
        }
        pub(super) fn key(&mut self) -> io::Result<Key> {
            if self.repeats > 0 {
                self.repeats -= 1;
                return Ok(self.repeated_key);
            }
            loop {
                let e = unsafe {
                    let mut record: INPUT_RECORD = std::mem::zeroed();
                    let mut count = 0;
                    if ReadConsoleInputW(self.handle, &mut record, 1, &mut count) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if count == 0 {
                        return Ok(Key::Closed);
                    }
                    if u32::from(record.EventType) != KEY_EVENT {
                        continue;
                    }
                    record.Event.KeyEvent
                };
                if e.bKeyDown == 0 {
                    continue;
                }
                let k = match e.wVirtualKeyCode {
                    0x25 => Key::Left,
                    0x27 => Key::Right,
                    0x26 => Key::Up,
                    0x28 => Key::Down,
                    0x24 => Key::Home,
                    0x23 => Key::End,
                    0x2e => Key::Delete,
                    _ => {
                        let u = unsafe { e.uChar.UnicodeChar };
                        if (0xd800..=0xdbff).contains(&u) {
                            self.high = Some(u);
                            continue;
                        }
                        let ch = if let Some(high) =
                            self.high.take().filter(|_| (0xdc00..=0xdfff).contains(&u))
                        {
                            char::from_u32(
                                0x10000 + (((high as u32 - 0xd800) << 10) | (u as u32 - 0xdc00)),
                            )
                        } else {
                            char::from_u32(u.into())
                        };
                        ch.map(character).unwrap_or(Key::Ignore)
                    }
                };
                self.repeated_key = k;
                self.repeats = e.wRepeatCount.saturating_sub(1);
                return Ok(k);
            }
        }
    }
    impl Drop for Raw {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.handle, self.saved);
            }
        }
    }
    pub(super) fn columns() -> usize {
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) != 0 {
                (info.srWindow.Right - info.srWindow.Left + 1).max(1) as usize
            } else {
                80
            }
        }
    }
}
