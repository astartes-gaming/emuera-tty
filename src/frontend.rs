//! Frontend abstraction: rendering the console and collecting input.
//!
//! The VM never talks to the terminal directly: when it needs input it
//! calls [`Frontend::input`], which shows the console and returns what was
//! typed or clicked. [`Headless`] is the plain stdin/stdout frontend used by
//! `--headless`, tests and scripts; the full-screen one is `tty::Tty`.

use crate::console::{Console, Line};
use crate::resources::Resources;
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone, Copy, PartialEq)]
/// What the script is waiting for.
pub enum InputKind {
    /// INPUT / TINPUT / ONEINPUT
    Int,
    /// INPUTS and string variants
    Str,
    /// WAIT / WAITANYKEY: any key or click continues
    Wait,
}

#[derive(Debug, Clone)]
pub struct InputReq {
    pub kind: InputKind,
    /// ONEINPUT: a single key is enough
    pub one: bool,
    /// TINPUT / TWAIT: give up after this long
    pub timeout_ms: Option<u64>,
    /// FORCEWAIT: a wait message skipping stops at
    pub stop_skip: bool,
}

/// What INPUTMOUSEKEY reports (Emuera's RESULT:0 = 1 click, 2 wheel,
/// 3 key, 4 timeout). Positions are cells (0-based column, row); the VM
/// turns them into Emuera's pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum RawInput {
    /// `btn`: 0 left, 1 middle, 2 right; `button`: the printed button
    /// clicked, if any
    Click {
        btn: u8,
        cell: (usize, usize),
        button: Option<crate::vm::value::Value>,
    },
    /// +1 up, -1 down
    Wheel {
        up: bool,
        cell: (usize, usize),
    },
    /// Windows key code (Keys enum) and with modifiers (KeyData)
    Key {
        code: i64,
        data: i64,
    },
    Timeout,
    Quit,
    /// an Emuera-Anchor hotkey for the VM
    Hotkey(Hotkey),
    /// a debug request (`--mcp`): the VM runs it and asks again
    Debug(DebugAction),
}

/// A typed character as a Windows key code (letters upper-case, Shift
/// added for capitals), for INPUTMOUSEKEY.
pub fn char_keycode(c: char) -> (i64, i64) {
    match c {
        'a'..='z' => (c.to_ascii_uppercase() as i64, c.to_ascii_uppercase() as i64),
        'A'..='Z' => (c as i64, c as i64 | 0x10000),
        '0'..='9' | ' ' => (c as i64, c as i64),
        '\r' | '\n' => (13, 13),
        _ => (c as i64, c as i64),
    }
}

/// An ordinary input's answer as INPUTMOUSEKEY's: a typed number counts as clicking
/// that button, `@click` / `@rclick` / `@mclick` as that click ([`typed_click`]),
/// Enter / other text as key presses.
pub fn raw_from_input(r: InputResult) -> RawInput {
    match r {
        InputResult::Quit => RawInput::Quit,
        InputResult::Hotkey(h) => RawInput::Hotkey(h),
        // (only the TUI has a debug panel, and it handles its own)
        InputResult::Timeout | InputResult::Debug(_) | InputResult::CtrlZRevert { .. } => RawInput::Timeout,
        InputResult::Text { value: t, .. } | InputResult::Line(t) | InputResult::Skip(t) => {
            if let Some(click) = typed_click(&t) {
                return click;
            }
            match t.trim().parse::<i64>() {
                Ok(v) => RawInput::Click { btn: 0, cell: (0, 0), button: Some(crate::vm::value::Value::Int(v)) },
                Err(_) => {
                    let (code, data) = t.chars().next().map(char_keycode).unwrap_or((13, 13));
                    RawInput::Key { code, data }
                }
            }
        }
    }
}

/// A mouse click typed as text, for INPUTMOUSEKEY where there is no mouse
/// (`--headless`, `--mcp`): `@click`, `@rclick` (right) or `@mclick`
/// (middle), optionally followed by the value of the button clicked
/// (`@rclick 5`, `@click SORT,LEVEL`). Without a value it is a click on no
/// button, as on empty space. None when `typed` isn't one of these.
pub fn typed_click(typed: &str) -> Option<RawInput> {
    let typed = typed.trim();
    let (word, value) = match typed.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, Some(rest.trim())),
        None => (typed, None),
    };
    let btn = match word.to_ascii_lowercase().as_str() {
        "@click" | "@lclick" => 0,
        "@mclick" => 1,
        "@rclick" => 2,
        _ => return None,
    };
    let button = value.filter(|v| !v.is_empty()).map(|v| match v.parse::<i64>() {
        Ok(n) => crate::vm::value::Value::Int(n),
        Err(_) => crate::vm::value::Value::Str(v.to_string()),
    });
    Some(RawInput::Click { btn, cell: (0, 0), button })
}

/// One recorded input: the value sent to the VM on replay, and the text
/// shown in the input-history UI (button label for clicks, the typed text
/// otherwise, `[WAIT] …` for skipped waits).
#[derive(Debug, Clone, PartialEq)]
pub struct InputEntry {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputResult {
    Text {
        value: String,
        label: String,
    },
    /// a line typed and entered: the VM expands its macro syntax (`\n`,
    /// `\e`, `(…)*n`, see `macros.rs`) into the inputs it stands for
    Line(String),
    /// the input, given with a right click (or Tab): from here on the WAIT
    /// family passes by itself until an input needs a value (Emuera's
    /// message skip)
    Skip(String),
    Timeout,
    Quit,
    /// the player pressed an Emuera-Anchor hotkey the VM acts on
    Hotkey(Hotkey),
    /// the debug panel asks the VM for something; it asks for the input
    /// again afterwards
    Debug(DebugAction),
    /// the settings overlay asks to revert to an earlier input point:
    /// drop `inputs_to_drop` inputs from the ctrl-z history; if
    /// `backup_saves`, copy current saves to undo-keep/ first; if
    /// `keep_saves`, don't revert the save slots of this generation.
    CtrlZRevert {
        inputs_to_drop: usize,
        backup_saves: bool,
        keep_saves: bool,
    },
}

/// What the debug panel asks of the VM.
#[derive(Debug, Clone, PartialEq)]
pub enum DebugAction {
    /// evaluate the watches and read the stack trace again
    Refresh,
    /// run a debug command (a statement, or an expression to print)
    Command(String),
    /// the same, where the CALL family may also run (`--mcp`'s `run`:
    /// Emuera's debug console refuses it)
    Call(String),
    /// the panel was closed: save the watch list and the console log
    Close,
}

/// Hotkeys handled by the VM (restarting is the frontend's own business).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hotkey {
    /// Ctrl-T: back to the title screen
    Title,
    /// F5 / Ctrl-E: read the ERB files again, keeping the game's state
    Reload,
    /// the game's settings (emuera.config) were changed: read them again
    Config,
    /// Ctrl-Z: undo the last input (rewind to the last save and repeat every
    /// input except the last one), when the game's config enables it
    Undo,
}

pub trait Frontend {
    /// Show whatever is new in the console without waiting for input.
    fn flush(&mut self, con: &mut Console, res: &mut Resources);
    /// Show the console and block until the user answers `req`.
    fn input(&mut self, con: &mut Console, res: &mut Resources, req: &InputReq) -> InputResult;
    /// Console width in half-width columns.
    fn cols(&self) -> usize;
    /// Console height in lines (CLIENTHEIGHT); headless has no real height.
    fn rows(&self) -> usize {
        40
    }
    /// Does this frontend own the whole screen (so stray stderr output
    /// would corrupt it)?
    fn is_fullscreen(&self) -> bool {
        false
    }
    /// Does it show pictures? (Not: a game's own font is reported as not
    /// in use, so a game with a text fallback for its font's symbols
    /// uses it; see gamefont.rs.)
    fn shows_pictures(&self) -> bool {
        false
    }
    /// Called now and then while a script runs: has the user asked to quit
    /// (Ctrl+C) or gone away (terminal closed)? Other typed keys stay queued.
    fn poll_interrupt(&mut self) -> bool {
        false
    }
    /// Between the inputs of a typed macro: has the player pressed Esc to
    /// stop it (Emuera's `KillMacro`)?
    fn macro_stop(&mut self) -> bool {
        false
    }
    /// Show output while a script computes (every 150 ms)? Headless runs
    /// don't, so what they print doesn't depend on how fast the machine is.
    fn live_updates(&self) -> bool {
        true
    }

    /// The script has been computing for a while: show that it is busy
    /// (`con.running` names the function).
    fn busy(&mut self, _con: &Console) {}
    /// Show the console now even with REDRAW off (AWAIT).
    fn refresh(&mut self, con: &mut Console, res: &mut Resources) {
        self.flush(con, res);
    }
    /// INPUTMOUSEKEY: wait for a click, a wheel step or a key, or the
    /// timeout. Without a mouse: see [`raw_from_input`].
    fn input_raw(&mut self, con: &mut Console, res: &mut Resources, timeout_ms: Option<u64>) -> RawInput {
        let req = InputReq { kind: InputKind::Str, one: false, timeout_ms, stop_skip: false };
        raw_from_input(self.input(con, res, &req))
    }
    /// Where the mouse is (0-based column, row), if the frontend knows.
    fn mouse_cell(&self) -> Option<(usize, usize)> {
        None
    }
    /// AWAIT: show the console and, for `ms`, take what the player does
    /// without waiting for an answer, as Emuera's window keeps doing:
    /// typing goes into the input box, the mouse moves the hover, keys and
    /// clicks are noted for GETKEY. True when they asked to quit.
    fn await_input(&mut self, con: &mut Console, res: &mut Resources, ms: u64) -> bool {
        self.refresh(con, res);
        if self.is_fullscreen() && ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        false
    }
    /// GETTEXTBOX: what is typed in the input box.
    fn textbox(&self) -> String {
        String::new()
    }
    /// SETTEXTBOX / CLEARTEXTBOX.
    fn set_textbox(&mut self, _s: &str) {}
    /// MOUSEB: the value of the button under the pointer ("" for none).
    fn hover_value(&self) -> String {
        String::new()
    }
    /// The width in half-width cells the game's window has, if the text
    /// wraps to something else (the player's text size on Android).
    fn window_cols(&self) -> Option<usize> {
        None
    }
    /// GETKEY (`triggered` false: held now) / GETKEYTRIGGERED (pressed
    /// since asked last), by Windows key code (1 left button, 2 right…).
    fn key_state(&mut self, _code: i64, _triggered: bool) -> bool {
        false
    }
    /// Override the width, for frontends with no real terminal size.
    fn set_cols(&mut self, _cols: usize) {}
    /// The game folder and where its saves are (for the save manager).
    fn set_game(&mut self, _game: &std::path::Path, _save_dir: &std::path::Path) {}
    /// The VM's current ctrl-z input history, so frontends that show it
    /// (the Tty settings overlay) can display it. Called before each
    /// `input` with the latest recorded inputs, plus an optional value to
    /// pre-fill in the input box when reverting to an earlier input point.
    fn set_ctrl_z_inputs(&mut self, _inputs: &[InputEntry], _prefill: Option<&str>) {}
    /// During a CTRL-Z rewind: how many inputs remain to be replayed and the
    /// delay (ms) between them. Called on every replayed input so frontends
    /// that draw a top bar can show progress. Default: no-op.
    fn ctrl_z_replay(&mut self, _remaining: usize, _delay_ms: u64) {}
    /// Show a Yes/No confirmation dialog (for infinite loop warning, etc.).
    /// Returns true for Yes, false for No. Default: false (safe default).
    fn confirm(&mut self, _con: &mut Console, _res: &mut Resources, _msg: &str) -> bool {
        false
    }
    /// Show a second confirmation dialog with custom button labels.
    /// Returns true for first button (e.g., "Exit anyway"), false for second (e.g., "Wait...").
    fn confirm2(&mut self, _con: &mut Console, _res: &mut Resources, _msg: &str) -> bool {
        false
    }
    fn shutdown(&mut self) {}
    /// Read a line of input for the debugger REPL.
    /// Default: read from stdin (for Headless/scripted use).
    fn debugger_input(&mut self, _con: &mut Console, _res: &mut Resources, prompt: &str) -> String {
        use std::io::{self, Write};
        eprint!("{}", prompt);
        let _ = io::stderr().flush();
        let mut line = String::new();
        match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => String::new(),
            Ok(_) => line.trim_end_matches(['\r', '\n']).to_string(),
        }
    }
}

/// A frontend supplied by whoever embeds the engine (the Android app): used
/// in place of the one the options would pick.
pub static EXTERNAL: std::sync::Mutex<Option<Box<dyn Frontend + Send>>> = std::sync::Mutex::new(None);

/// Line-oriented frontend for tests / pipes: prints plain text, reads stdin.
/// Line-oriented frontend: prints finished lines to stdout, reads answers
/// line by line from stdin; WAITs continue immediately. End of input quits.
pub struct Headless {
    printed: usize,
    gen_seen: usize,
    dropped_seen: usize,
    pub echo_input: bool,
    lines_in: Box<dyn BufRead>,
    width: usize,
    /// EMUERA_LOG_STYLE=emuera: only the lines the game printed, as
    /// Emuera's log has them (no prompt or blank line at each input), so
    /// the test suite's expected output compares with emuera.log
    log_style: bool,
    /// the long-computation note was printed
    loop_noted: bool,
}

impl Headless {
    pub fn new(echo_input: bool) -> Headless {
        Headless {
            printed: 0,
            gen_seen: 0,
            dropped_seen: 0,
            echo_input,
            lines_in: Box::new(io::BufReader::new(io::stdin())),
            width: 80,
            log_style: std::env::var("EMUERA_LOG_STYLE").as_deref() == Ok("emuera"),
            loop_noted: false,
        }
    }

    fn line_out(l: &Line) -> String {
        Console::line_text(l)
    }
}

impl Frontend for Headless {
    fn live_updates(&self) -> bool {
        false
    }
    fn flush(&mut self, con: &mut Console, _res: &mut Resources) {
        // Lines can be removed (CLEARLINE, REUSELASTLINE, history limit)
        // and new ones added since the last flush: rewind past removals.
        self.printed = self.printed.saturating_sub(con.dropped_front - self.dropped_seen);
        self.dropped_seen = con.dropped_front;
        self.printed = self.printed.min(con.low_water).min(con.lines.len());
        con.low_water = usize::MAX;
        let mut out = io::stdout().lock();
        for l in &con.lines[self.printed..] {
            let _ = writeln!(out, "{}", Self::line_out(l));
        }
        self.printed = con.lines.len();
        let _ = out.flush();
        con.dirty = false;
        self.gen_seen = con.gen as usize;
    }

    fn input(&mut self, con: &mut Console, res: &mut Resources, req: &InputReq) -> InputResult {
        if self.log_style {
            self.flush(con, res);
        } else if !con.cur.is_empty() {
            // show partial line as a prompt
            let partial =
                Line { segs: con.cur.clone(), align: con.align, gen: con.gen, temporary: false, cols: con.width + 1, kojo: false, src: 0, wait: con.waits };
            self.flush(con, res);
            print!("{}", Self::line_out(&partial));
        } else {
            self.flush(con, res);
        }
        if req.kind == InputKind::Wait {
            if !self.log_style {
                println!();
            }
            return InputResult::Text { value: String::new(), label: String::new() };
        }
        // EMUERA_LIST_BUTTONS=1: the values the buttons on screen send, even
        // those that don't show a number (map cells), for scripted play
        if std::env::var_os("EMUERA_LIST_BUTTONS").is_some() {
            // (", " between values, a comma inside one written `\,`: string
            // buttons like eraMegatenP's "SORT,LEVEL")
            let vals: Vec<String> = con.button_values().iter().map(|v| v.to_string().replace(',', "\\,")).collect();
            if !vals.is_empty() {
                println!("[buttons: {}]", vals.join(", "));
            }
        }
        let mut s = String::new();
        match self.lines_in.read_line(&mut s) {
            Ok(0) | Err(_) => InputResult::Quit,
            Ok(_) => {
                let s = s.trim_end_matches(['\r', '\n']).to_string();
                if self.echo_input {
                    println!("> {}", s);
                } else if !self.log_style {
                    println!();
                }
                InputResult::Line(s)
            }
        }
    }

    fn cols(&self) -> usize {
        self.width
    }

    fn set_cols(&mut self, cols: usize) {
        self.width = cols;
    }

    fn debugger_input(&mut self, _con: &mut Console, _res: &mut Resources, prompt: &str) -> String {
        use std::io::Write;
        eprint!("{}", prompt);
        let _ = io::stderr().flush();
        let mut line = String::new();
        match self.lines_in.read_line(&mut line) {
            Ok(0) | Err(_) => String::new(),
            Ok(_) => line.trim_end_matches(['\r', '\n']).to_string(),
        }
    }

    /// The long-computation alert (InfiniteLoopAlertTime): no one is here to
    /// answer, so the script goes on, as Emuera does until the player stops
    /// it. Quitting here cut scripted runs short on slow machines and
    /// under emulation (a big game's day change takes seconds there),
    /// silently and with exit status 0. A note goes to stderr, once.
    fn confirm(&mut self, _con: &mut Console, _res: &mut Resources, msg: &str) -> bool {
        if !self.loop_noted {
            self.loop_noted = true;
            eprintln!("note: {} (Emuera would ask whether to stop it; going on)", msg.lines().nth(1).unwrap_or("long computation"));
        }
        false
    }

    fn confirm2(&mut self, _con: &mut Console, _res: &mut Resources, _msg: &str) -> bool {
        false
    }
}
