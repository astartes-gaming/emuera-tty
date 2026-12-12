//! The interpreter: variable resolution, expression evaluation, the
//! instruction loop and function calls. System flow lives in `system.rs`,
//! built-in commands/functions in `builtins.rs`.
//!
//! ## Variables
//!
//! Every variable is an [`Arr`] (`vars.rs`), even scalars. Where it lives:
//!
//! | kind | storage |
//! |---|---|
//! | system globals (FLAG, RESULT…) and ERH `#DIM`s | `Vm::globals`, created on first use |
//! | character variables (CFLAG, TALENT…, `#DIM CHARADATA`) | `Vm::charas[i].vars`, by number (`Vm::chara_names`) |
//! | a function's LOCAL/ARG and non-DYNAMIC private `#DIM`s | `Vm::statics[FUNC][NAME]` |
//! | `#DIM DYNAMIC` privates | the call's [`Frame::vars`] |
//! | `#DIM REF` parameters | an alias in [`Frame::refs`] to the caller's storage |
//!
//! [`Vm::locate`] turns a [`VarRef`] into a [`Place`] — which array
//! ([`Loc`]) and which flat element — and everything else reads and writes
//! through places. Indices that are bare names are looked up in the
//! variable's CSV name table (`ABL:技巧`).
//!
//! ## Control
//!
//! Errors and non-local exits (`BEGIN`, `QUIT`) travel as `Err(Ctrl)` so
//! `?` unwinds the Rust call stack back to the system loop. A user `CALL`
//! is a Rust call into [`Vm::call_func`], which runs [`Vm::exec`] on a new
//! [`Frame`]; deep ERB recursion therefore needs the big stack `main`
//! gives the VM thread.

pub mod builtins;
pub mod ctrlz;
pub mod datatable;
pub mod debugger;
pub mod debugwin;
pub mod erasav;
mod memstats;
pub mod save;
pub mod sql;
pub mod system;
pub mod textsav;
pub mod value;
pub mod vars;

use crate::ast::*;
use crate::console::Console;
use crate::csvdata::{table_for_var, GameCsv};
use crate::frontend::{Frontend, InputEntry, InputKind, InputReq, InputResult};
use crate::fxhash::{HashMap, HashSet};
use crate::loader::sjis_len;
use crate::parser::Program;
use crate::resources::Resources;
use crate::vm::debugger::Debugger;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

/// Target EE version for compatibility behavior
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EeVersion {
    /// Baseline EEv56 (original emuera-tty behavior)
    EEv56,
    /// EEv56 with AnonTW fixes from Shakes4cc (string operators, CHKDATA, encoding, etc.)
    EEv56AnonTw,
    /// Official EEv57 (includes string operator fix, CHKDATA version, encoding improvements)
    EEv57,
}

impl EeVersion {
    /// Parse from environment variable or settings
    pub fn from_env() -> Self {
        match std::env::var("EMUERA_EE_VERSION").ok().as_deref() {
            Some("EEv56-anontw") => EeVersion::EEv56AnonTw,
            Some("EEv57") => EeVersion::EEv57,
            _ => EeVersion::EEv56,
        }
    }

    /// Whether string >= and <= use correct semantics (not the Emuera quirk)
    pub fn correct_string_comparison(&self) -> bool {
        matches!(self, EeVersion::EEv56AnonTw | EeVersion::EEv57)
    }
}
// Arc (aliased as Rc): parsed programs are built on several threads
use std::sync::Arc as Rc;
use value::*;
use vars::*;

/// Per-call scratch cell used by loops and SELECTCASE (see `Instr`).
#[derive(Clone, Debug)]
pub enum Slot {
    None,
    /// FOR/REPEAT: (end, step)
    For(i64, i64),
    /// SELECTCASE: the value being matched
    Sel(Value),
}

/// A variable's evaluated indices, without a heap allocation (Emuera
/// arrays have at most three dimensions, plus a character index).
#[derive(Default, Clone, Copy)]
pub struct Idx {
    n: u8,
    v: [i64; 4],
}

impl std::ops::Deref for Idx {
    type Target = [i64];
    fn deref(&self) -> &[i64] {
        &self.v[..self.n as usize]
    }
}

/// One active function call.
pub struct Frame {
    pub func: Rc<Function>,
    /// its statements (kept while it runs, whatever happens to memory)
    pub body: Rc<Body>,
    /// Index of the next instruction to run.
    pub pc: usize,
    /// `#DIM DYNAMIC` privates (fresh each call).
    pub vars: HashMap<String, Arr>,
    pub slots: Vec<Slot>,
    /// `#DIM REF` parameters: name -> the caller's variable
    pub refs: HashMap<String, Loc>,
}

/// One character added with ADDCHARA: its character-variable arrays,
/// created lazily on first access, by the variable's number in
/// [`CharaNames`] (the same in every character).
#[derive(Default, Clone)]
pub struct Chara {
    pub vars: Vec<Option<Arr>>,
    /// NAME, CALLNAME, NICKNAME, MASTERNAME never set (bits 1, 2, 4, 8):
    /// null in Emuera, which leaves them out of saves
    pub names_unset: u8,
}

impl Chara {
    /// The array numbered `id`, if this character has it yet.
    pub fn var_mut(&mut self, id: u32) -> Option<&mut Arr> {
        self.vars.get_mut(id as usize)?.as_mut()
    }

    /// The array numbered `id`, made by `make` if it isn't there yet.
    pub fn var_or(&mut self, id: u32, make: impl FnOnce() -> Arr) -> &mut Arr {
        let i = id as usize;
        if self.vars.len() <= i {
            self.vars.resize_with(i + 1, || None);
        }
        self.vars[i].get_or_insert_with(make)
    }
}

/// Character variables' names, numbered as they are first used: a
/// character keeps its arrays in a `Vec` by these numbers, so a variable
/// reference (which remembers its number) reaches its array without
/// hashing the name.
#[derive(Default)]
pub struct CharaNames {
    ids: HashMap<String, u32>,
    names: Vec<Name>,
}

impl CharaNames {
    /// The number of `name`, given now if it has none.
    pub fn id(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.ids.get(name) {
            return i;
        }
        let i = self.names.len() as u32;
        self.ids.insert(name.to_string(), i);
        self.names.push(name.into());
        i
    }

    pub fn get(&self, name: &str) -> Option<u32> {
        self.ids.get(name).copied()
    }

    pub fn name(&self, id: u32) -> &str {
        &self.names[id as usize]
    }
}

/// The bit of a character name string in `Chara::names_unset`.
pub fn name_bit(var: &str) -> u8 {
    match var {
        "NAME" => 1,
        "CALLNAME" => 2,
        "NICKNAME" => 4,
        "MASTERNAME" => 8,
        _ => 0,
    }
}

/// Which array a [`Place`] is in.
#[derive(Clone, Debug)]
pub enum Loc {
    /// a slot in `Vm::globals`
    Global(usize),
    /// `#DIM DYNAMIC` in the current frame
    Frame(Name),
    /// a variable in a specific (caller's) frame, for REF parameters
    FrameAt(usize, Name),
    /// function-owned storage: slot in `Vm::statics`
    Static(usize),
    /// (character index, variable's number in `Vm::chara_names`)
    Chara(usize, u32),
    /// read-only computed value (CHARANUM, RAND:n, GAMEBASE_*…)
    Ro(Value),
}

/// A resolved variable element: array + row-major flat index.
pub struct Place {
    pub loc: Loc,
    pub flat: usize,
}

/// SFMT (MT19937) random number generator, matching Emuera's MTRandom.
/// Period: 2^19937 - 1
pub struct Sfmt {
    /// Internal state vector (624 u32 = 19968 bits)
    state: [u32; 624],
    /// Index of next value to return (0..624)
    idx: usize,
}

impl Sfmt {
    const N: usize = 156; // MEXP / 128 + 1 = 19937/128 + 1
    const N32: usize = 624; // N * 4
    const POS1: usize = 122; // cPOS1
    const SL1: usize = 18; // cSL1
    const SR1: usize = 11; // cSR1
    const MSK1: u32 = 0xdfffffef;
    const MSK2: u32 = 0xddfecb7f;
    const MSK3: u32 = 0xbffaffff;
    const MSK4: u32 = 0xbffffff6;
    const PARITY1: u32 = 0x00000001;
    const PARITY2: u32 = 0x00000000;
    const PARITY3: u32 = 0x00000000;
    const PARITY4: u32 = 0x13c9e684;

    /// Create a new SFMT with the given seed (lower 32 bits used, matching Emuera).
    pub fn new(seed: u64) -> Self {
        let mut sfmt = Self {
            state: [0; 624],
            idx: 624, // Force regeneration on first call
        };
        sfmt.init_gen_rand(seed as u32);
        sfmt
    }

    /// Initialize generator with 32-bit seed (matches Emuera's init_gen_rand).
    fn init_gen_rand(&mut self, seed: u32) {
        self.state[0] = seed;
        for i in 1..Self::N32 {
            self.state[i] = 1812433253_u32.wrapping_mul(self.state[i - 1] ^ (self.state[i - 1] >> 30)).wrapping_add(i as u32);
        }
        self.period_certification();
        self.idx = Self::N32;
    }

    /// Period certification (matches Emuera's period_certification).
    fn period_certification(&mut self) {
        let parity = [Self::PARITY1, Self::PARITY2, Self::PARITY3, Self::PARITY4];
        let mut inner = 0u32;
        for i in 0..4 {
            inner ^= self.state[i] & parity[i];
        }
        // Match C#: for (i = 16; i > 0; i >>= 1) — shifts 16, 8, 4, 2, 1
        let mut i = 16;
        while i > 0 {
            inner ^= inner >> i;
            i >>= 1;
        }
        inner &= 1;
        if inner == 1 {
            return;
        }
        // Check NG, and modification
        for i in 0..4 {
            let mut work = 1u32;
            for _ in 0..32 {
                if (work & parity[i]) != 0 {
                    self.state[i] ^= work;
                    return;
                }
                work <<= 1;
            }
        }
    }

    /// Generate the next 624 values (matches Emuera's gen_rand_all_19937).
    #[allow(non_snake_case)]
    fn gen_rand_all(&mut self) {
        let p = &mut self.state;
        let cN = Self::N;
        let cN32 = Self::N32;
        let cPOS1 = Self::POS1;
        let cSL1 = Self::SL1;
        let cSR1 = Self::SR1;
        let cMSK1 = Self::MSK1;
        let cMSK2 = Self::MSK2;
        let cMSK3 = Self::MSK3;
        let cMSK4 = Self::MSK4;

        let mut a = 0;
        let mut b = cPOS1 * 4;
        let mut c = (cN - 2) * 4;
        let mut d = (cN - 1) * 4;

        loop {
            p[a + 3] = p[a + 3] ^ (p[a + 3] << 8) ^ (p[a + 2] >> 24) ^ (p[c + 3] >> 8) ^ ((p[b + 3] >> cSR1) & cMSK4) ^ (p[d + 3] << cSL1);
            p[a + 2] = p[a + 2] ^ (p[a + 2] << 8) ^ (p[a + 1] >> 24) ^ (p[c + 3] << 24) ^ (p[c + 2] >> 8) ^ ((p[b + 2] >> cSR1) & cMSK3) ^ (p[d + 2] << cSL1);
            p[a + 1] = p[a + 1] ^ (p[a + 1] << 8) ^ (p[a] >> 24) ^ (p[c + 2] << 24) ^ (p[c + 1] >> 8) ^ ((p[b + 1] >> cSR1) & cMSK2) ^ (p[d + 1] << cSL1);
            p[a] = p[a] ^ (p[a] << 8) ^ (p[c + 1] << 24) ^ (p[c] >> 8) ^ ((p[b] >> cSR1) & cMSK1) ^ (p[d] << cSL1);

            c = d;
            d = a;
            a += 4;
            b += 4;
            if b >= cN32 {
                b = 0;
            }
            if a >= cN32 {
                break;
            }
        }
    }

    /// Get next 32-bit random value (matches Emuera's NextUInt32).
    pub fn next_u32(&mut self) -> u32 {
        if self.idx >= Self::N32 {
            self.gen_rand_all();
            self.idx = 0;
        }
        let val = self.state[self.idx];
        self.idx += 1;
        val
    }

    /// Get next 64-bit random value (matches Emuera's NextUInt64).
    pub fn next_u64(&mut self) -> u64 {
        ((self.next_u32() as u64) << 32) | (self.next_u32() as u64)
    }

    /// Reseed with a new seed (matches Emuera's MTRandom constructor with seed).
    pub fn reseed(&mut self, seed: u64) {
        self.init_gen_rand(seed as u32);
    }

    /// Get internal state for DUMPRAND (624 state words + index).
    pub fn get_state(&self) -> [u64; 625] {
        let mut out = [0u64; 625];
        for i in 0..624 {
            out[i] = self.state[i] as u64;
        }
        out[624] = self.idx as u64;
        out
    }

    /// Set internal state from DUMPRAND / save data.
    pub fn set_state(&mut self, data: &[u64; 625]) {
        for i in 0..624 {
            self.state[i] = data[i] as u32;
        }
        self.idx = data[624] as usize;
    }
}

/// The whole interpreter state.
pub struct Vm {
    pub prog: Program,
    pub csv: GameCsv,
    pub con: Console,
    pub fe: Box<dyn Frontend>,
    pub res: Resources,
    pub globals: Globals,
    /// function-owned storage; a slot keeps its number for good (emptied
    /// on RESETDATA, made again on next use), so references cache it
    pub statics: Vec<Option<Arr>>,
    /// (function name, variable) → slot in `statics`
    static_index: HashMap<(String, String), usize>,
    pub charas: Vec<Chara>,
    /// the numbers of character variables' names (see [`CharaNames`])
    pub chara_names: CharaNames,
    /// The call stack, innermost last.
    pub frames: Vec<Frame>,
    /// ERH `#DIM` declarations by name (sizes / flags for lookups).
    pub user_dims: HashMap<String, DimDecl>,
    /// `prog.global_dims` indices in Emuera's creation (and save) order
    pub dim_order: std::cell::OnceCell<Vec<usize>>,
    /// inputs asked for so far, and when to run @__INJECT
    inputs_seen: u64,
    inject_at: Option<u64>,
    /// CALLTRAIN: the commands to run one after another, and how many ran
    pub ctrain: Option<(Vec<i64>, usize)>,
    /// DOTRAIN: may it be used now (inside @EVENTTRAIN, @SHOW_STATUS,
    /// @SHOW_USERCOM, @EVENTCOMEND or @USERCOM), and the command it chose,
    /// which runs once that event has ended
    pub dotrain_ok: bool,
    pub dotrain: Option<i64>,
    /// set before @EVENTCOMEND; a WAIT clears it, else one follows it
    pub comend_wait: bool,
    /// PLAYSOUND / PLAYBGM (None: silent)
    pub sound: Option<crate::sound::Sound>,
    /// reads and parses the ERB files again (the reload hotkey)
    pub reloader: Option<Box<dyn FnMut() -> Program>>,
    /// Emuera-EM MAP_* string maps, by (case-sensitive) name
    pub maps: HashMap<String, StrMap>,
    /// Emuera-EM DT_* data tables, by (case-sensitive) name
    pub dts: HashMap<String, datatable::DataTable>,
    /// XML_DOCUMENT's documents, by key (see `xml_fn`)
    pub xml_docs: HashMap<String, crate::xml::Element>,
    /// extensions LOADTEXT/SAVETEXT may use with a path (config), plus txt
    pub text_exts: Vec<String>,
    /// save folder / compression, from the config
    pub save_opts: save::SaveOpts,
    /// VarExt*.csv: Emuera-EM data saved with the game
    pub varext: save::VarExt,
    /// REF bindings collected by `call_args` for the next `call_func`
    pending_refs: Vec<(String, Loc)>,
    /// Emuera-Anchor's translate flag (doc/anchor.md §2). `tr_run` is
    /// Anchor's `runScriptProc(translate)`: on while the engine runs
    /// statements in a translated game, and the caller's `tr_eval` while a
    /// `#FUNCTION` called inside an expression runs. `tr_eval` is the flag
    /// of the expression being evaluated: cleared at every statement, set
    /// by the statements that pass it on (PRINT, string assignment,
    /// RETURNF…). A flagged read of a CSV name or STR translates it.
    tr_run: bool,
    pub(crate) tr_eval: bool,
    /// Emuera-Anchor: evaluating a constant as Anchor folded it at load
    /// (`tr_const`): CSV names come out translated whatever `tr_eval` says.
    tr_fold: bool,
    /// Emuera-Anchor: the current instruction's `Body::tr_line` byte (the
    /// table a folded value is looked up in, `translate::line_byte`).
    tr_line: u8,
    /// Emuera-Anchor: the game has TR files (`Tr::active`).
    tr_on: bool,
    /// Emuera-Anchor's memory: (original, table) of names read untranslated
    /// that have a translation, newest last (`tr_remember`).
    tr_memory: std::collections::VecDeque<(String, &'static str)>,
    /// Emuera-Anchor's `lastRet`: the last successful flagged translation.
    tr_last: String,
    /// `EMUERA_TRACE`: log calls whose name contains this.
    trace: Option<String>,
    /// `EMUERA_MEMSTATS`: the file the memory report goes to.
    memstats: Option<String>,
    /// Target EE version (EEv56, EEv56-anontw, EEv57) for compatibility behavior
    ee_version: EeVersion,
    /// Debugger state (enabled via EMUERA_DEBUG=1 or --debug).
    debugger: Debugger,
    /// user function calls so far
    calls: u64,
    /// roughly the memory compiled function bodies take (those that can
    /// be compiled again), and how much they may (`EMUERA_CODE_MB`)
    code_bytes: usize,
    pub code_budget: usize,
    /// huge functions whose code was let go as they returned the first
    /// time (see `call_func_in`), by address: called again, they are kept
    big_dropped: HashSet<usize>,
    /// SFMT (MT19937) random number generator state
    rng: Sfmt,
    /// Ctrl-Z undo state (Emuera-EM's `Runtime/Utils/CtrlZ.cs`).
    ctrl_z: crate::vm::ctrlz::CtrlZ,
    /// Warnings already printed (each is shown once).
    warned: HashSet<String>,
    pub game_dir: PathBuf,
    /// ONEINPUT系命令でマウスによる2文字以上の入力を許可する: a one-key input
    /// keeps a longer answer (else only its first character, as Emuera)
    /// the game's Emuera settings ([`crate::emuconfig::Values`])
    pub cfg: std::sync::Arc<crate::emuconfig::Values>,
    /// キャラクタ変数の引数を補完しない (cached: read on every character
    /// variable access without its character)
    chara_no_target: bool,
    /// the frontend shows no pictures: a font from the game's font/ folder
    /// is reported as not in use (`Vm::reported_font`, gamefont.rs)
    pub hide_game_fonts: bool,
    /// the `<button>` open where a `<div>` starts (and whether a
    /// `<clearbutton>` is): its content, laid out as an HTML_PRINT of its
    /// own, starts inside it (html.rs `html_div`)
    pub html_outer_button: Option<(Option<value::Value>, bool)>,
    /// Emuera.NET's SQLite databases (sql.rs)
    pub sql: sql::Sql,
    /// 擬似変数RANDの仕様をeramakerに合わせる (cached)
    compat_rand: bool,
    /// `--strict`: unimplemented commands are errors, not warnings.
    pub strict: bool,
    /// FLOWINPUT / FLOWINPUTS settings for the shop's own input:
    /// (default, use it on empty input, string input, default string,
    /// skip the input and take the default)
    pub flow_input: (i64, bool, bool, String, bool),
    /// SKIPLOG: message skipping on (MESSKIP)
    pub mes_skip: bool,
    /// the inputs a typed line still holds (`macros::expand`), each with
    /// its `\e`: given to the next inputs one by one
    macro_queue: std::collections::VecDeque<(String, bool)>,
    /// instructions run, for the periodic screen update (`tick`)
    ticks: u32,
    last_draw: std::time::Instant,
    /// Infinite loop detection: time of last input (or last prompt "No").
    loop_check_time: std::time::Instant,
    /// ISTIMEOUT: did the last timed input expire?
    pub is_timeout: bool,
    pub last_input: String,
    /// Current system phase (TITLE, SHOP, TRAIN…), see `system.rs`.
    pub state: String,
    /// Warnings collected so far.
    pub log: Vec<String>,
    /// Keep warnings in `log` instead of printing them (full-screen UI).
    pub defer_warnings: bool,
    /// `EMUERA_CREATE_UNDO_LOG=1`: path of the undo log being written during
    /// a CTRL-Z rewind, if any.
    undo_log_path: Option<PathBuf>,
    /// `EMUERA_CREATE_PLAYER_LOG=1`: path of the player input log, if any.
    player_log_path: Option<PathBuf>,
}

/// The VM thread's stack size, as `main` got it (Haiku allows a thread
/// under 16 MB, not the 512 MB asked for).
static STACK_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(512 << 20);

/// Native stack allowed per nested user call: a CALL takes about 2 KB, a
/// #FUNCTION recursing inside an expression about 3 KB (x86-64 release),
/// so this leaves room to spare. 512 MB gives the 4000 levels; Haiku's
/// 16 MB about 1000.
const CALL_STACK_BYTES: usize = 16 << 10;

pub fn set_stack_bytes(n: usize) {
    STACK_BYTES.store(n, std::sync::atomic::Ordering::Relaxed);
}

pub fn stack_bytes() -> usize {
    STACK_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Nested user calls allowed before reporting a stack overflow: 4000, or
/// fewer on a smaller stack.
fn max_depth() -> usize {
    (stack_bytes() / CALL_STACK_BYTES).clamp(16, 4000)
}

/// A built-in variable's dimensions with VariableSize.csv applied.
pub(crate) fn sized_dims(varsize: &HashMap<String, Vec<usize>>, name: &str, def: &VarDef) -> Vec<usize> {
    match varsize.get(name) {
        Some(d) if !d.is_empty() && !def.dims.is_empty() => d.iter().take(def.dims.len().max(1)).copied().collect(),
        _ => def.dims.to_vec(),
    }
}

/// The seed the random generator was last set with (at start, from
/// `EMUERA_SEED` or the clock, or by RANDOMIZE / INITRAND), for the settings
/// overlay to show. The seed's bits (an `i64` read back with `as i64`), in
/// `crate::atomic64` because ARMv5, 32-bit PowerPC, MIPS... have no std
/// `AtomicI64`.
pub static CURRENT_SEED: crate::atomic64::AtomicU64 = crate::atomic64::AtomicU64::new(0);
/// The seed at startup (before RANDOMIZE/INITRAND changes it), for the
/// settings overlay to show.
pub static INITIAL_SEED: crate::atomic64::AtomicU64 = crate::atomic64::AtomicU64::new(0);

impl Vm {
    pub fn new(prog: Program, csv: GameCsv, res: Resources, fe: Box<dyn Frontend>, game_dir: PathBuf, cfg: std::sync::Arc<crate::emuconfig::Values>) -> Vm {
        if let Ok(p) = std::env::var("EMUERA_PROFILE") {
            prof::start(p);
        }
        // EMUERA_SEED=N makes runs repeatable (tests, bug reports)
        let seed = std::env::var("EMUERA_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x1234_5678));
        CURRENT_SEED.store(seed, std::sync::atomic::Ordering::Relaxed);
        INITIAL_SEED.store(seed, std::sync::atomic::Ordering::Relaxed);
        let tr_run = csv.tr.active();
        // EMUERA_VM_DEBUG=1 or --vm-debug enables the interactive debugger
        let debug_enabled = std::env::var("EMUERA_VM_DEBUG").is_ok();
        debugger::set_debug_enabled(debug_enabled);

        let rng = Sfmt::new(seed);
        let initial_rng = rng.get_state();
        // EMUERA_CREATE_PLAYER_LOG=1: log player inputs to
        // <game root>/emuera-tty-logs/player-log-N.txt (next available N).
        let player_log_path = if std::env::var("EMUERA_CREATE_PLAYER_LOG").as_deref() == Ok("1") {
            let log_dir = game_dir.join("emuera-tty-logs");
            let _ = std::fs::create_dir_all(&log_dir);
            let mut idx = 0usize;
            while log_dir.join(format!("player-log-{}.txt", idx)).exists() {
                idx += 1;
            }
            Some(log_dir.join(format!("player-log-{}.txt", idx)))
        } else {
            None
        };

        let mut vm = Vm {
            prog,
            csv,
            con: Console::new(),
            fe,
            res,
            globals: Default::default(),
            statics: Vec::new(),
            static_index: HashMap::default(),
            charas: Vec::new(),
            chara_names: CharaNames::default(),
            frames: Vec::new(),
            user_dims: HashMap::default(),
            dim_order: Default::default(),
            inputs_seen: 0,
            inject_at: std::env::var("EMUERA_INJECT_AT").ok().and_then(|n| n.parse().ok()),
            ctrain: None,
            dotrain_ok: false,
            dotrain: None,
            comend_wait: false,
            sound: None,
            reloader: None,
            maps: HashMap::default(),
            dts: HashMap::default(),
            xml_docs: HashMap::default(),
            text_exts: vec!["txt".into()],
            save_opts: save::SaveOpts::default(),
            varext: save::VarExt::load(crate::loader::find_dir_ci(&game_dir, "CSV").as_deref()),
            pending_refs: Vec::new(),
            tr_run,
            tr_eval: false,
            tr_fold: false,
            tr_line: 0,
            tr_on: tr_run,
            tr_memory: Default::default(),
            tr_last: String::new(),
            trace: std::env::var("EMUERA_TRACE").ok().map(|t| t.to_uppercase()),
            memstats: std::env::var("EMUERA_MEMSTATS").ok(),
            ee_version: EeVersion::from_env(),
            debugger: Debugger::new(),
            calls: 0,
            code_bytes: 0,
            code_budget: crate::sys::memory_budget("EMUERA_CODE_MB", 16),
            big_dropped: HashSet::default(),
            rng: Sfmt::new(seed),
            ctrl_z: crate::vm::ctrlz::CtrlZ::new(cfg.bool("Ctrl-Zで元に戻す機能を有効にする"), initial_rng),
            warned: HashSet::default(),
            chara_no_target: cfg.bool("キャラクタ変数の引数を補完しない"),
            hide_game_fonts: false,
            html_outer_button: None,
            sql: sql::Sql::default(),
            compat_rand: cfg.bool("擬似変数RANDの仕様をeramakerに合わせる"),
            cfg,
            game_dir,
            strict: false,
            flow_input: (0, false, false, String::new(), false),
            mes_skip: false,
            macro_queue: Default::default(),
            ticks: 0,
            last_draw: std::time::Instant::now(),
            loop_check_time: std::time::Instant::now(),
            is_timeout: false,
            last_input: String::new(),
            state: "TITLE".into(),
            log: Vec::new(),
            defer_warnings: false,
            undo_log_path: None,
            player_log_path,
        };
        vm.defer_warnings = vm.fe.is_fullscreen();
        vm.con.width = vm.fe.cols().saturating_sub(1).max(20);
        vm.con.engine_dir = vm.game_dir.clone();
        vm.init_data();
        vm
    }

    /// An Emuera-Anchor hotkey: back to the title (Emuera's GotoTitle: a
    /// clear screen, no SPRITECREATE sprites or client background, default
    /// colours; unwinds as BEGIN TITLE), or reload the ERB files.
    pub fn hotkey(&mut self, h: crate::frontend::Hotkey) -> VmResult<()> {
        match h {
            crate::frontend::Hotkey::Title => {
                self.con.clear_lines(usize::MAX);
                self.con.cur.clear();
                self.res.dispose_all_sprites(false);
                self.res.cbg.clear();
                self.con.style.fg = self.con.default_fg;
                self.con.skip_disp = false;
                self.ctrain = None;
                Err(Ctrl::Begin("TITLE".into()))
            }
            crate::frontend::Hotkey::Reload => {
                self.reload_erb();
                Ok(())
            }
            crate::frontend::Hotkey::Config => {
                self.reload_config();
                Ok(())
            }
            crate::frontend::Hotkey::Undo => self.ctrl_z_revert(1, false, false),
        }
    }

    /// Revert to an earlier input point: drop `inputs_to_drop` inputs from
    /// the ctrl-z history, optionally back up current saves first, restore
    /// save slots and RNG state (unless `keep_saves`), then replay the
    /// remaining inputs except the one being reverted to (that one is
    /// pre-filled in the input box instead). The shared implementation behind
    /// Ctrl-Z and the input-history reverter.
    pub fn ctrl_z_revert(&mut self, inputs_to_drop: usize, backup_saves: bool, keep_saves: bool) -> VmResult<()> {
        if !self.ctrl_z.enabled {
            return Ok(());
        }
        let base = self.ctrl_z.generation_base();
        let in_generation = self.ctrl_z.current_load_point().is_some_and(|_| self.ctrl_z.inputs.len() > base);
        let n = self.ctrl_z.rewind_n(inputs_to_drop);
        if n == 0 {
            return Ok(());
        }
        // EMUERA_CREATE_UNDO_LOG=1: log every replayed input during this
        // rewind to <game root>/emuera-tty-logs/undo-log-N.txt (next available N).
        if std::env::var("EMUERA_CREATE_UNDO_LOG").as_deref() == Ok("1") {
            let log_dir = self.game_dir.join("emuera-tty-logs");
            let _ = std::fs::create_dir_all(&log_dir);
            let mut idx = 0usize;
            while log_dir.join(format!("undo-log-{}.txt", idx)).exists() {
                idx += 1;
            }
            self.undo_log_path = Some(log_dir.join(format!("undo-log-{}.txt", idx)));
        }
        // Emuera's GotoTitle clears the screen when going back to the title;
        // undo does the same for the scrollback so the replay starts clean.
        self.con.clear_lines(usize::MAX);
        self.con.cur.clear();
        // The entry the player wants to revert to is the last remaining one;
        // its value is pre-filled in the input box instead of being auto-sent.
        self.ctrl_z.pending_input = self.ctrl_z.inputs.last().map(|e| e.value.clone());
        // Clamp base to the post-rewind input count to avoid slice panics when
        // reverting to an entry before the last load.
        let base = base.min(self.ctrl_z.inputs.len());
        // Replay everything before the selected entry (the last one), not the
        // selected entry itself.
        let end = self.ctrl_z.inputs.len().saturating_sub(1);
        if backup_saves && in_generation {
            self.backup_current_saves()?;
        }
        if in_generation {
            // Generation ≥ 1: revert every save slot that existed at the
            // last load, optionally delete newly created save files,
            // restore RNG, load that slot, and go to __LOADED.
            let lp = self.ctrl_z.current_load_point().expect("in_generation implies a load point");
            let slot = lp.slot;
            let rng = lp.rng;
            let slot_states: Vec<(i64, Vec<u8>)> = lp.slot_states.clone();
            let existing_paths: Vec<PathBuf> = lp.existing_paths.clone();
            self.rng.set_state(&rng);
            // Revert all save slots that existed at load time.
            for (s, bytes) in &slot_states {
                let path = self.save_path(*s);
                if let Err(e) = fs::write(&path, bytes) {
                    self.warn(&format!("ctrl-z: reverting save {}: {}", s, e));
                }
            }
            // Delete newly created save files unless keep_saves.
            if !keep_saves {
                if let Ok(entries) = fs::read_dir(self.save_dir()) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_file()
                            && path.extension().is_some_and(|e| e == "sav")
                            && path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("save"))
                            && !existing_paths.contains(&path)
                        {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            }
            // Only replay inputs from this generation (after the load),
            // not pre-load inputs and not the selected input itself.
            self.ctrl_z.replay = self.ctrl_z.inputs[base..end].iter().cloned().collect();
            self.load_slot(slot)?;
            Err(Ctrl::Begin("__LOADED".into()))
        } else {
            // Generation 0: restore initial RNG and go to title.
            self.rng.set_state(&self.ctrl_z.initial_rng_state);
            self.ctrl_z.replay = self.ctrl_z.inputs[..end].iter().cloned().collect();
            Err(Ctrl::Begin("TITLE".into()))
        }
    }

    /// Back up the current save files into
    /// `<game root>/undo-keep/retain-YYMMDD-HHMMSS/` before they get
    /// reverted. Returns Ok(()) even if nothing could be backed up.
    fn backup_current_saves(&mut self) -> VmResult<()> {
        let save_dir = self.save_dir();
        let sav_files: Vec<PathBuf> = match fs::read_dir(&save_dir) {
            Ok(entries) => entries
                .flatten()
                .filter(|e| {
                    e.path().is_file()
                        && e.path().extension().is_some_and(|e| e == "sav")
                        && e.path().file_name().is_some_and(|n| n.to_string_lossy().starts_with("save"))
                })
                .map(|e| e.path())
                .collect(),
            Err(_) => return Ok(()),
        };
        if sav_files.is_empty() {
            return Ok(());
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs().to_string()).unwrap_or_else(|_| "0".to_string());
        let retain_dir = self.game_dir.join(format!("undo-keep/retain-{}", stamp));
        fs::create_dir_all(&retain_dir).map_err(|e| Ctrl::Error(format!("{}: {}", retain_dir.display(), e), false))?;
        for src in &sav_files {
            let name = src.file_name().unwrap();
            let dst = retain_dir.join(name);
            if let Err(e) = fs::copy(src, &dst) {
                self.warn(&format!("ctrl-z: backing up {}: {}", name.to_string_lossy(), e));
            }
        }
        Ok(())
    }

    /// The recorded ctrl-z inputs, oldest first. Exposed so the Tty
    /// settings overlay can show the history list.
    #[allow(dead_code)]
    pub fn ctrl_z_inputs(&self) -> &[InputEntry] {
        &self.ctrl_z.inputs
    }

    /// Append one line to the player input log
    /// (`EMUERA_CREATE_PLAYER_LOG=1`), if enabled. Skipped while a CTRL-Z
    /// replay is underway: replayed inputs go to the undo log instead.
    fn player_log(&mut self, entry: &str) {
        if self.ctrl_z.replaying {
            return;
        }
        if let Some(path) = &self.player_log_path {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = f.write_all(entry.as_bytes());
                let _ = f.write_all(b"\n");
            }
        }
    }

    /// Milliseconds to sleep between replayed inputs during a CTRL-Z rewind.
    /// `EMUERA_CTRL_Z_REPLAY_MS=N` locks this to any number of milliseconds;
    /// otherwise the `ctrl_z_replay_delay` setting applies (instant = 0).
    /// Read live so the setting takes effect without restarting.
    fn ctrl_z_replay_delay_ms() -> u64 {
        std::env::var("EMUERA_CTRL_Z_REPLAY_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or_else(|| {
            match crate::settings::Settings::load().get("ctrl_z_replay_delay") {
                "instant" => 0,
                v => v.parse::<u64>().unwrap_or(0),
            }
        })
    }

    /// Read the game's settings again (changed on the settings page).
    pub fn reload_config(&mut self) {
        let cfg = crate::emuconfig::Values::read(&self.game_dir);
        let apply = cfg.after(&self.cfg);
        self.cfg = std::sync::Arc::new(cfg);
        self.chara_no_target = self.cfg.bool("キャラクタ変数の引数を補完しない");
        self.compat_rand = self.cfg.bool("擬似変数RANDの仕様をeramakerに合わせる");
        self.ctrl_z.enabled = self.cfg.bool("Ctrl-Zで元に戻す機能を有効にする");
        crate::emuconfig::load(&apply, &mut self.con, &mut self.text_exts, &mut self.save_opts);
    }

    /// Is `name` a `#DIM CONST` without indices, here (the function's own
    /// or a global one)?
    fn is_const_scalar(&self, name: &str) -> bool {
        let own = self.frames.last().and_then(|fr| fr.body.dims.iter().find(|d| d.name == name));
        match own {
            Some(d) => d.is_const && d.dims.is_empty(),
            None => self.user_dims.get(name).is_some_and(|d| d.is_const && !d.is_chara && d.dims.is_empty()),
        }
    }

    /// The reload hotkey (Emuera's ReloadErb): parse the ERB files again
    /// and carry on with the game as it is. Functions already running
    /// finish in their old version; `#DIM`s new in the ERH files are
    /// added, changed ones keep their current size.
    pub fn reload_erb(&mut self) {
        let Some(mut f) = self.reloader.take() else { return };
        self.con.print("Reloading ERB…");
        self.con.newline();
        self.fe.flush(&mut self.con, &mut self.res);
        let t0 = std::time::Instant::now();
        let prog = f();
        self.reloader = Some(f);
        let errors = prog.errors.len();
        self.prog = prog;
        // (Emuera-Anchor's memory starts again with the scripts)
        self.tr_memory.clear();
        self.tr_last.clear();
        self.dim_order = Default::default();
        self.code_bytes = 0;
        // caches keyed by the old functions' addresses
        let dims = self.prog.global_dims.clone();
        for d in &dims {
            self.user_dims.insert(d.name.clone(), d.clone());
            if !d.is_chara && !self.globals.contains_key(&d.name) {
                if let Ok(a) = self.make_dim(d) {
                    self.globals.insert(d.name.clone(), a);
                }
            }
        }
        let n = self.prog.funcs.len();
        self.con.print(&format!("Reloaded {} functions in {:.1?} ({} parse errors)", n, t0.elapsed(), errors));
        self.con.newline();
        for e in self.prog.errors.iter().take(10) {
            self.con.print(&format!("  {}", e));
            self.con.newline();
        }
    }

    /// (Re)initialise all non-GLOBAL data: called at start and on RESETDATA.
    pub fn init_data(&mut self) {
        let keep: Vec<(String, Arr)> = self
            .globals
            .iter()
            .filter(|(k, _)| k.as_str() == "GLOBAL" || k.as_str() == "GLOBALS" || self.user_dims.get(*k).map(|d| d.is_global).unwrap_or(false))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.globals.clear();
        self.charas.clear();
        // function-owned LOCAL/ARG and static #DIMs go back to defaults too
        self.statics.fill(None);
        for (k, v) in keep {
            self.globals.insert(k, v);
        }
        // user globals from ERH
        let dims = self.prog.global_dims.clone();
        for d in &dims {
            self.user_dims.insert(d.name.clone(), d.clone());
        }
        // sizes may name CONSTs declared in later files: allocate in passes
        let mut todo: Vec<&DimDecl> = dims.iter().filter(|d| !d.is_chara && !self.globals.contains_key(&d.name)).collect();
        loop {
            let mut failed = Vec::new();
            for d in &todo {
                match self.make_dim(d) {
                    Ok(a) => {
                        self.globals.insert(d.name.clone(), a);
                    }
                    Err(e) => failed.push((*d, e)),
                }
            }
            if failed.is_empty() || failed.len() == todo.len() {
                for (d, e) in &failed {
                    self.warn(&format!("#DIM {}: {:?}", d.name, e));
                }
                break;
            }
            todo = failed.into_iter().map(|(d, _)| d).collect();
        }
        // CSV initial values
        let strs = self.csv.str_init.clone();
        for (i, s) in strs {
            self.global_arr("STR").set(i.max(0) as usize, Value::Str(s));
        }
        let prices: Vec<(i64, i64)> = self.csv.item_price.iter().map(|(a, b)| (*a, *b)).collect();
        for (i, p) in prices {
            self.global_arr("ITEMPRICE").set(i.max(0) as usize, Value::Int(p));
        }
        self.global_arr("MASTER").set_i(0, 0);
        self.global_arr("TARGET").set_i(0, 1);
        self.global_arr("ASSI").set_i(0, -1);
        self.global_arr("EJAC").set_i(0, 10000);
        // PBAND:0 starts at _Replace.csv's PBANDの初期値 (4), as in Emuera's SetDefaultValue.
        let pband = self.csv.replace.get("PBANDの初期値").and_then(|s| s.trim().parse().ok()).unwrap_or(4);
        self.global_arr("PBAND").set_i(0, pband);
        // Emuera's level tables (_Replace.csv may give its own, `a/b/c…`)
        for (var, key, def) in [
            ("PALAMLV", "PALAMLVの初期値", &[0i64, 100, 500, 3000, 10000, 30000, 60000, 100000, 150000, 250000][..]),
            ("EXPLV", "EXPLVの初期値", &[0, 1, 4, 20, 50, 200][..]),
        ] {
            let vals: Vec<i64> = match self.csv.replace.get(key) {
                Some(s) => s.split('/').filter_map(|x| x.trim().parse().ok()).collect(),
                None => def.to_vec(),
            };
            let a = self.global_arr(var);
            for (i, v) in vals.into_iter().enumerate().take(a.len()) {
                a.set_i(i, v);
            }
        }
    }

    /// Allocate a `#DIM` declaration: evaluate its sizes and initialisers.
    fn make_dim(&mut self, d: &DimDecl) -> VmResult<Arr> {
        let mut dims = Vec::new();
        for e in &d.dims {
            dims.push(self.eval(e)?.as_int().max(0) as usize);
        }
        if dims.is_empty() {
            dims.push(d.init.len().max(1));
        }
        // a #DIM without size is a scalar unless initialised with several values
        let dims_eff: Vec<usize> = if d.dims.is_empty() && d.init.len() <= 1 { vec![] } else { dims };
        let mut a = Arr::new(d.is_str, &dims_eff);
        for (i, e) in d.init.clone().iter().enumerate() {
            let v = self.eval(e)?;
            a.set(i, v);
        }
        Ok(a)
    }

    /// Record a warning, once per distinct message. Printed to stderr right
    /// away in headless mode; the full-screen UI shows them after quitting
    /// (`log`), since writing mid-frame would scribble over the screen.
    pub fn warn(&mut self, msg: &str) {
        if self.warned.insert(msg.to_string()) {
            if !self.defer_warnings {
                eprintln!("warning: {}", msg);
            }
            self.log.push(msg.to_string());
        }
    }

    // ---------------------------------------------------------------- rng
    /// RAND:n — uniform 0..n via SFMT (MT19937), matching Emuera's MTRandom.
    pub fn rand(&mut self, n: i64) -> i64 {
        if n <= 0 {
            return 0;
        }
        // Emuera's NextInt64(max) returns NextUInt64() % max
        (self.rng.next_u64() % (n as u64)) as i64
    }

    /// RANDOMIZE / INITRAND: reseed.
    pub fn seed(&mut self, s: i64) {
        CURRENT_SEED.store(s as u64, std::sync::atomic::Ordering::Relaxed);
        self.rng.reseed(s as u64);
    }

    /// Sync RNG state from RANDDATA global array (after loading a save).
    #[allow(unreachable_code)]
    pub fn sync_rng_from_randdata(&mut self) {
        // intentionally skip; AnonTW's Emuera seems to skip it, and not
        // skipping it here breaks save randomness
        return;

        if let Some(arr) = self.globals.get("RANDDATA") {
            if arr.len() >= 625 {
                let mut state = [0u64; 625];
                for i in 0..625 {
                    state[i] = arr.get(i).as_int() as u64;
                }
                self.rng.set_state(&state);
            }
        }
    }

    // ------------------------------------------------------------ variables
    fn var_def_dims(&self, name: &str, def: &VarDef) -> Vec<usize> {
        sized_dims(&self.csv.varsize, name, def)
    }

    /// A global array, created with its default size on first use.
    /// The global slot `v` names (remembered in the reference).
    fn global_slot(&mut self, v: &VarRef) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        match v.gslot.load(Relaxed) {
            0 => {
                let s = self.globals.slot_of(&v.name);
                v.gslot.store(s as u32 + 1, Relaxed);
                s
            }
            s => s as usize - 1,
        }
    }

    pub fn global_arr(&mut self, name: &str) -> &mut Arr {
        // one lookup when it exists (the raw pointer only works around the
        // borrow checker's conditional-return limitation)
        if let Some(a) = self.globals.get_mut(name) {
            let a: *mut Arr = a;
            return unsafe { &mut *a };
        }
        {
            let a = match system_var(name) {
                Some(def) => Arr::new(def.is_str, &self.var_def_dims(name, def)),
                None => Arr::new(false, &[1]),
            };
            self.globals.insert(name.to_string(), a);
        }
        self.globals.get_mut(name).unwrap()
    }

    /// Character `c`'s array for `name`, created on first use (system
    /// character variable or `#DIM CHARADATA`).
    pub fn chara_arr(&mut self, c: usize, name: &str) -> &mut Arr {
        let id = self.chara_names.id(name);
        self.chara_arr_id(c, id)
    }

    /// [`Vm::chara_arr`] by the variable's number.
    pub fn chara_arr_id(&mut self, c: usize, id: u32) -> &mut Arr {
        // one lookup when it exists (see global_arr)
        if let Some(a) = self.charas[c].var_mut(id) {
            let a: *mut Arr = a;
            return unsafe { &mut *a };
        }
        {
            let name = self.chara_names.name(id).to_string();
            let name = name.as_str();
            // one copy per character: sparse from a smaller size
            let a = if let Some(def) = system_var(name) {
                Arr::sized(def.is_str, &self.var_def_dims(name, def), SPARSE_CHARA)
            } else if let Some(d) = self.user_dims.get(name).cloned() {
                let mut dims = Vec::new();
                for e in &d.dims {
                    dims.push(self.eval(e).map(|v| v.as_int()).unwrap_or(1).max(0) as usize);
                }
                Arr::sized(d.is_str, &dims, SPARSE_CHARA)
            } else {
                Arr::new(false, &[1])
            };
            self.charas[c].var_or(id, || a);
        }
        self.charas[c].var_mut(id).unwrap()
    }

    pub fn get_global_i(&mut self, name: &str, i: usize) -> i64 {
        self.global_arr(name).get_i(i)
    }
    pub fn set_global_i(&mut self, name: &str, i: usize, v: i64) {
        self.global_arr(name).set_i(i, v)
    }
    pub fn set_result(&mut self, v: i64) {
        self.set_global_i("RESULT", 0, v)
    }
    pub fn set_results(&mut self, s: String) {
        self.global_arr("RESULTS").set(0, Value::Str(s))
    }

    fn frame_private(&self, name: &str) -> Option<&DimDecl> {
        let f = self.frames.last()?;
        f.body.dims.iter().find(|d| d.name == name)
    }

    /// Is `name` resolvable as a variable here (used for CSV-name indices)?
    pub fn var_exists(&self, name: &str) -> bool {
        if let Some(f) = self.frames.last() {
            if f.vars.contains_key(name) || f.body.dims.iter().any(|d| d.name == name) {
                return true;
            }
        }
        matches!(name.split_once('@').map_or(name, |(b, _)| b), "LOCAL" | "LOCALS" | "ARG" | "ARGS")
            || self.user_dims.contains_key(name)
            || system_var(name).is_some()
            || pseudo_var(name)
    }

    /// [`Vm::var_exists`] answered from the reference's cached name
    /// information (no lookups by name): true means it is a variable.
    /// Emuera reads a bare identifier as a CSV name only inside a variable's
    /// index (ExpressionParser: `varCode != __NULL__`); as an argument
    /// anywhere else one that isn't a variable is CanNotInterpreted.
    pub(super) fn reject_bare_name(&mut self, e: &Expr) -> VmResult<()> {
        if let Expr::Var(v) = e {
            if v.idx.is_empty() && !self.known_var(v) && !self.var_exists(&v.name) {
                return Err(Ctrl::Error(em!("Error.CanNotInterpreted", "\"{0}\"は解釈できない識別子です", "\"{0}\" is not a known identifier", v.name), false));
            }
        }
        Ok(())
    }

    fn known_var(&mut self, v: &VarRef) -> bool {
        let i = self.var_info(v);
        i.private || i.is_static || i.user.is_some() || i.pseudo || i.system.is_some()
    }

    /// One index value. A bare identifier that isn't a variable, or a
    /// string, is a CSV name looked up in `table` (or a table named after
    /// the variable, for ERD files: `NAME.ERD` for a 1-D array, `NAME@k.ERD`
    /// for index k of a multi-dimensional one, given as `dim`).
    fn eval_index(&mut self, e: &Expr, table: Option<&str>, var: &str) -> VmResult<i64> {
        self.eval_index_dim(e, table, var, None)
    }

    fn eval_index_dim(&mut self, e: &Expr, table: Option<&str>, var: &str, dim: Option<usize>) -> VmResult<i64> {
        match e {
            Expr::Var(v) if v.idx.is_empty() && !self.known_var(v) && !self.var_exists(&v.name) => {
                if let Some(t) = table {
                    if let Some(i) = self.csv.lookup(t, &v.name) {
                        return Ok(i);
                    }
                }
                if let Some(d) = dim {
                    if let Some(i) = self.csv.lookup(&format!("{}@{}", var.to_uppercase(), d), &v.name) {
                        return Ok(i);
                    }
                }
                if let Some(i) = self.csv.lookup(var, &v.name) {
                    return Ok(i);
                }
                err(format!("'{}' is neither a variable nor a {} name", v.name, table.unwrap_or(var)))
            }
            Expr::Str(s) => self.index_by_name(s, table, var, dim),
            // an expression that gives a string (`BASE:ARG:(ARGS)`) names
            // the element too, as in Emuera; Emuera-Anchor reads it without
            // the translate flag (VariableStrArgTerm: GetStrValue(exm))
            _ => {
                let tr = std::mem::replace(&mut self.tr_eval, false);
                let v = self.eval(e);
                self.tr_eval = tr;
                match v? {
                    Value::Str(s) => self.index_by_name(&s, table, var, dim),
                    v => Ok(v.as_int()),
                }
            }
        }
    }

    /// The element a CSV name stands for in `var`'s index.
    fn index_by_name(&self, s: &str, table: Option<&str>, var: &str, dim: Option<usize>) -> VmResult<i64> {
        let t = table.unwrap_or(var);
        if let Some(i) = self.csv.lookup(t, s).or_else(|| self.csv.lookup(t, &s.to_uppercase())) {
            return Ok(i);
        }
        if let Some(i) = dim.and_then(|d| self.csv.lookup(&format!("{}@{}", var.to_uppercase(), d), s)) {
            return Ok(i);
        }
        err(format!("unknown {} name \"{}\"", t, s))
    }

    /// All indices of `v` from position `from` (1 skips a character index).
    fn eval_indices(&mut self, v: &VarRef, from: usize, table: Option<&str>) -> VmResult<Idx> {
        let mut out = Idx::default();
        let n = v.idx.len();
        for (k, e) in v.idx.iter().enumerate().skip(from) {
            // the usual case: a number or a plain counter
            let i = match e {
                Expr::Int(i) => *i,
                _ => {
                    // CSV names apply to the last index (and to every index of
                    // ERD vars); CDFLAG's two take CDFLAG1's and CDFLAG2's
                    // (ConstantData.GetKeywordDictionary: erarl)
                    let t = match (&*v.name, k - from) {
                        ("CDFLAG", 0) => Some("CDFLAG1"),
                        ("CDFLAG", _) => Some("CDFLAG2"),
                        _ if k + 1 == n => table,
                        _ => None,
                    };
                    let dim = (n - from > 1).then_some(k - from + 1);
                    self.eval_index_dim(e, t, &v.name, dim)?
                }
            };
            if out.n as usize == out.v.len() {
                return err(format!("{}: too many indices", v.name));
            }
            out.v[out.n as usize] = i;
            out.n += 1;
        }
        Ok(out)
    }

    /// TARGET: the default character for character variables.
    pub fn target(&mut self) -> i64 {
        self.get_global_i("TARGET", 0)
    }

    fn chara_index(&mut self, c: i64, name: &str) -> VmResult<usize> {
        if c < 0 || c as usize >= self.charas.len() {
            return err(format!("{}: character index {} out of range (CHARANUM={})", name, c, self.charas.len()));
        }
        Ok(c as usize)
    }

    /// How `v`'s name resolves in the running function (cached: the same
    /// name in the same function always means the same kind of variable).
    fn var_info(&mut self, v: &VarRef) -> VarInfo {
        let name = &*v.name;
        let ni = match v.cache.load(std::sync::atomic::Ordering::Relaxed) {
            0 => {
                let table = match table_for_var(name) {
                    Some(t) => Tbl::Static(t),
                    None if self.csv.tables.contains_key(name) => Tbl::Own,
                    None => Tbl::None,
                };
                let n = NameInfo {
                    hash: name_hash(name),
                    table,
                    // Emuera's LOCAL/ARG family is per-function storage that
                    // persists across calls (reset by RESETDATA / load)
                    local_family: match name {
                        "LOCAL" => 1,
                        "LOCALS" => 2,
                        "ARG" => 3,
                        "ARGS" => 4,
                        _ => 0,
                    },
                    user: self.user_dims.get(name).map(|d| (d.is_chara, d.dims.len())),
                    csv_name: name.ends_with("NAME") && name != "NAME" && table_for_var(name).is_some(),
                    pseudo: pseudo_var(name),
                    system: system_var(name),
                };
                v.cache.store(n.pack(), std::sync::atomic::Ordering::Relaxed);
                n
            }
            packed => NameInfo::unpack(packed),
        };
        // the function's own #DIMs win over everything else
        // skey: its entry in the function's static slot cache
        let own = |f: &Frame| {
            let dims = &f.body.dims;
            let hs = f.body.dim_hashes.get_or_init(|| dims.iter().map(|d| name_hash(&d.name)).collect());
            hs.iter().zip(dims).position(|(&h, d)| h == ni.hash && d.name == name)
        };
        let (private, is_static, skey) = match self.frames.last() {
            Some(f) if !f.body.dims.is_empty() => match own(f) {
                Some(k) => (true, f.body.dims[k].is_static, 4 + k as u32),
                None => (false, ni.local_family != 0, ni.local_family as u32 - (ni.local_family != 0) as u32),
            },
            Some(_) => (false, ni.local_family != 0, (ni.local_family as u32).saturating_sub(1)),
            None => (false, false, 0),
        };
        VarInfo { table: ni.table, private, is_static, skey, user: ni.user, csv_name: ni.csv_name, pseudo: ni.pseudo, system: ni.system }
    }

    /// Resolve a variable reference to a [`Place`]. Lookup order: REF
    /// aliases, the current function's privates and LOCAL/ARG, ERH `#DIM`s,
    /// CSV name tables (ABLNAME…), read-only pseudo variables, system
    /// variables, another function's LOCAL (`LOCAL@FUNC`). Unknown names
    /// are an error.
    pub fn locate(&mut self, v: &VarRef) -> VmResult<Place> {
        let name = &*v.name;
        let info = self.var_info(v);
        let table: Option<&str> = match info.table {
            Tbl::None => None,
            Tbl::Static(t) => Some(t),
            Tbl::Own => Some(name),
        };
        // 0. REF parameter aliases
        if let Some(loc) = self.frames.last().and_then(|f| if f.refs.is_empty() { None } else { f.refs.get(name) }).cloned() {
            let idx = self.eval_indices(v, 0, table)?;
            let a = self.arr_at(&loc).ok_or_else(|| Ctrl::Error(format!("{}: referenced variable is gone", name), false))?;
            let flat = a.flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(name, &e, false), false))?;
            return Ok(Place { loc, flat });
        }
        // 1. frame-local
        let (is_private, is_static) = (info.private, info.is_static);
        if is_static {
            // the slot is remembered in the reference, tagged with the function
            use std::sync::atomic::Ordering::Relaxed;
            let cached = {
                let body = &self.frames.last().unwrap().body;
                let cache = body.static_cache.get_or_init(|| (0..4 + body.dims.len()).map(|_| std::sync::atomic::AtomicU32::new(0)).collect());
                cache[info.skey as usize].load(Relaxed)
            };
            let slot = if cached != 0 {
                cached as usize - 1
            } else {
                let body = self.frames.last().unwrap().body.clone();
                let cache = body.static_cache.get().unwrap();
                // storage is per function name (event functions with one
                // name share it)
                let k = (self.frames.last().unwrap().func.name.to_string(), name.to_string());
                let s = match self.static_index.get(&k) {
                    Some(&s) => s,
                    None => {
                        self.statics.push(None);
                        self.static_index.insert(k, self.statics.len() - 1);
                        self.statics.len() - 1
                    }
                };
                cache[info.skey as usize].store(s as u32 + 1, Relaxed);
                s
            };
            if self.statics[slot].is_none() {
                let a = match self.frame_private(name).cloned() {
                    Some(d) => self.make_dim(&d)?,
                    None => {
                        // #LOCALSIZE / #LOCALSSIZE (1-D arrays still grow on write)
                        let f = &self.frames.last().unwrap().func;
                        match name {
                            "LOCAL" => Arr::new(false, &[if f.local_size > 0 { f.local_size as usize } else { 1000 }]),
                            "LOCALS" => Arr::new(true, &[if f.locals_size > 0 { f.locals_size as usize } else { 100 }]),
                            "ARG" => Arr::new(false, &[1000]),
                            _ => Arr::new(true, &[100]),
                        }
                    }
                };
                self.statics[slot] = Some(a);
            }
            let idx = self.eval_indices(v, 0, table)?;
            let flat = self.statics[slot].as_ref().unwrap().flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(name, &e, false), false))?;
            return Ok(Place { loc: Loc::Static(slot), flat });
        }
        // DYNAMIC privates: allocated per call by `call_func`
        if is_private {
            let idx = self.eval_indices(v, 0, table)?;
            let f = self.frames.last().unwrap();
            let a = f.vars.get(name).ok_or_else(|| Ctrl::Error(format!("{} not allocated", name), false))?;
            let flat = a.flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(name, &e, false), false))?;
            return Ok(Place { loc: Loc::Frame(v.name.clone()), flat });
        }
        // 2. user globals
        if let Some((is_chara, nd)) = info.user {
            if is_chara {
                return self.locate_chara(v, nd, table);
            }
            let idx = self.eval_indices(v, 0, table)?;
            let slot = self.global_slot(v);
            let a = self.globals.at_ref(slot).ok_or_else(|| Ctrl::Error(format!("{} not allocated", name), false))?;
            let flat = a.flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(name, &e, false), false))?;
            return Ok(Place { loc: Loc::Global(slot), flat });
        }
        // 3a. CSV name tables (ABLNAME, BASENAME, …) as real string arrays,
        // so FINDELEMENT / VARSIZE / array builtins can take them
        if info.csv_name {
            if let Some(t) = table_for_var(name) {
                let slot = self.global_slot(v);
                if self.globals.at_ref(slot).is_none() {
                    let tbl = self.csv.tables.get(t);
                    let max = tbl.and_then(|t| t.by_index.keys().max().copied()).unwrap_or(-1) + 1;
                    // Emuera's decideActualArraySize: the name array's own
                    // VariableSize.csv entry, else its variable's size
                    // (TRAINNAME has none: 1000; STRNAME follows STR)
                    let main = match t {
                        "STRNAME" => "STR",
                        t => t,
                    };
                    let own = self.csv.varsize.get(name).and_then(|d| d.first().copied());
                    let size = own
                        .or_else(|| system_var(main).map(|def| self.var_def_dims(main, def).last().copied().unwrap_or(0)))
                        .unwrap_or(if t == "TRAIN" { 1000 } else { 0 })
                        // (names past it kept, rather than lost)
                        .max(max.max(1) as usize);
                    let mut a = Arr::new(true, &[size]);
                    if let Some(tbl) = tbl {
                        for (i, s) in &tbl.by_index {
                            a.set((*i).max(0) as usize, Value::Str(s.clone()));
                        }
                    }
                    self.globals.insert(name.to_string(), a);
                }
                let idx = self.eval_indices(v, 0, table)?;
                let flat = self.globals.at_ref(slot).unwrap().flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(name, &e, false), false))?;
                return Ok(Place { loc: Loc::Global(slot), flat });
            }
        }
        // 3. pseudo variables
        if info.pseudo {
            let val = self.pseudo_value(v, table)?;
            return Ok(Place { loc: Loc::Ro(val), flat: 0 });
        }
        // 4. system variables
        if let Some(def) = info.system {
            if def.chara {
                return self.locate_chara(v, def.dims.len(), table);
            }
            let idx = self.eval_indices(v, 0, table)?;
            let slot = self.global_slot(v);
            if self.globals.at_ref(slot).is_none() {
                self.global_arr(name);
            }
            let a = self.globals.at_ref(slot).unwrap();
            let flat = a.flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(name, &e, false), false))?;
            return Ok(Place { loc: Loc::Global(slot), flat });
        }
        if let Some((base, func)) = name.split_once('@') {
            return self.locate_other_local(v, base, func);
        }
        // (Emuera-Anchor: `MYPARAM` finds a `#DIM MYPALAM`)
        if let Some(r) = crate::translate::param_renamed(name) {
            return self.locate(&VarRef::new(r.into(), v.idx.clone()));
        }
        err(format!("undefined variable '{}'", name))
    }

    /// `LOCAL@FUNC` (LOCALS, ARG, ARGS): that function's own LOCAL, the
    /// storage it uses itself (Emuera allows it, with a warning).
    fn locate_other_local(&mut self, v: &VarRef, base: &str, func: &str) -> VmResult<Place> {
        if !matches!(base, "LOCAL" | "LOCALS" | "ARG" | "ARGS") {
            return err(format!("{}: only LOCAL, LOCALS, ARG and ARGS can be another function's (@{})", v.name, func));
        }
        let Some(f) = self.prog.funcs.get(func).and_then(|fs| fs.first()).cloned() else {
            return err(format!("{}: there is no function @{}", v.name, func));
        };
        let k = (f.name.to_string(), base.to_string());
        let slot = match self.static_index.get(&k) {
            Some(&s) => s,
            None => {
                self.statics.push(None);
                self.static_index.insert(k, self.statics.len() - 1);
                self.statics.len() - 1
            }
        };
        if self.statics[slot].is_none() {
            self.statics[slot] = Some(match base {
                "LOCAL" => Arr::new(false, &[if f.local_size > 0 { f.local_size as usize } else { 1000 }]),
                "LOCALS" => Arr::new(true, &[if f.locals_size > 0 { f.locals_size as usize } else { 100 }]),
                "ARG" => Arr::new(false, &[1000]),
                _ => Arr::new(true, &[100]),
            });
        }
        let idx = self.eval_indices(v, 0, None)?;
        let flat = self.statics[slot].as_ref().unwrap().flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(&v.name, &e, false), false))?;
        Ok(Place { loc: Loc::Static(slot), flat })
    }

    /// Character variables: `CFLAG:c:i` names the character, `CFLAG:i`
    /// (one index fewer than the variable has) means TARGET's.
    fn locate_chara(&mut self, v: &VarRef, ndim: usize, table: Option<&str>) -> VmResult<Place> {
        let (c, rest) = if v.idx.len() > ndim {
            (self.eval(&v.idx[0])?.as_int(), 1)
        } else if self.chara_no_target && !v.idx.is_empty() {
            // キャラクタ変数の引数を補完しない: no TARGET for a missing
            // character (Emuera's VariableParser; a bare name is left as
            // TARGET's, see doc/settings-parity.md)
            // (an array: a character variable without one takes any index
            // given as the character)
            return err(em!(
                "Error.CanNotOmit1DCharaVarArg2",
                "キャラクタ配列変数\"{0}\"の引数は省略できません(コンフィグにより禁止が選択されています)",
                "the character array \"{0}\" needs its character argument (the game's settings don't allow leaving it out)",
                v.name
            ));
        } else {
            (self.target(), 0)
        };
        let ci = self.chara_index(c, &v.name)?;
        let idx = self.eval_indices(v, rest, table)?;
        // (the name's number, remembered in the reference)
        let id = match v.cslot.load(std::sync::atomic::Ordering::Relaxed) {
            0 => {
                let id = self.chara_names.id(&v.name);
                v.cslot.store(id + 1, std::sync::atomic::Ordering::Relaxed);
                id
            }
            s => s - 1,
        };
        let a = self.chara_arr_id(ci, id);
        let flat = a.flat(&idx).map_err(|e| Ctrl::Error(vars::index_error(&v.name, &e, true), false))?;
        Ok(Place { loc: Loc::Chara(ci, id), flat })
    }

    /// The array a location refers to (None for read-only values).
    pub fn arr_at(&mut self, loc: &Loc) -> Option<&mut Arr> {
        match loc {
            Loc::Global(s) => self.globals.at(*s),
            Loc::Frame(n) => self.frames.last_mut().and_then(|f| f.vars.get_mut(&**n)),
            Loc::FrameAt(d, n) => self.frames.get_mut(*d).and_then(|f| f.vars.get_mut(&**n)),
            Loc::Static(slot) => self.statics.get_mut(*slot).and_then(|a| a.as_mut()),
            Loc::Chara(c, id) => Some(self.chara_arr_id(*c, *id)),
            Loc::Ro(_) => None,
        }
    }

    pub fn get_place(&mut self, p: &Place) -> Value {
        if let Loc::Ro(v) = &p.loc {
            return v.clone();
        }
        let f = p.flat;
        self.arr_at(&p.loc).map(|a| a.get(f)).unwrap_or(Value::Int(0))
    }

    pub fn set_place(&mut self, p: &Place, val: Value) -> VmResult<()> {
        match &p.loc {
            Loc::Ro(_) => err("cannot assign to read-only variable"),
            loc => {
                let f = p.flat;
                if let Loc::Chara(c, id) = loc {
                    if self.charas.get(*c).is_some_and(|ch| ch.names_unset != 0) {
                        let bit = name_bit(self.chara_names.name(*id));
                        self.charas[*c].names_unset &= !bit;
                    }
                }
                if let Some(a) = self.arr_at(loc) {
                    a.set(f, val);
                }
                Ok(())
            }
        }
    }

    pub fn get_var(&mut self, v: &VarRef) -> VmResult<Value> {
        let p = self.locate(v)?;
        Ok(self.get_place(&p))
    }

    /// Assign to a variable. A few computed variables accept writes and
    /// are handled here (they have no backing array).
    pub fn set_var(&mut self, v: &VarRef, val: Value) -> VmResult<()> {
        // writable pseudo-ish strings
        if matches!(&*v.name, "WINDOW_TITLE" | "DRAWLINESTR" | "SAVEDATA_TEXT") {
            let s = val.into_string();
            match &*v.name {
                "WINDOW_TITLE" => self.con.title = s,
                "DRAWLINESTR" => self.con.drawline_str = s,
                _ => {
                    self.globals.get_or_insert_with("SAVEDATA_TEXT", || Arr::new(true, &[1])).set(0, Value::Str(s));
                }
            }
            return Ok(());
        }
        let p = self.locate(v)?;
        self.set_place(&p, val)
    }

    /// Write `val` to a variable the same statement already located as `p`,
    /// without working its indices out again: a statement that reads and
    /// writes one (SWAP, SETBIT, TIMES) must name one element even when an
    /// index is `RAND(…)`, as Emuera fixes it once (GetFixedVariableTerm).
    /// eraMegatenP shuffles enemy positions with `SWAP L_POS:LCOUNT,
    /// L_POS:RAND(7, 12)`.
    pub fn set_located(&mut self, v: &VarRef, p: &Place, val: Value) -> VmResult<()> {
        // (set_var's writable pseudo variables are scalars: no index)
        if matches!(&*v.name, "WINDOW_TITLE" | "DRAWLINESTR" | "SAVEDATA_TEXT") {
            return self.set_var(v, val);
        }
        self.set_place(p, val)
    }

    /// Whether the variable holds strings (decides parameter defaults etc.).
    pub fn var_is_str(&mut self, v: &VarRef) -> VmResult<bool> {
        let p = self.locate(v)?;
        Ok(self.place_is_str(&p))
    }

    fn place_is_str(&mut self, p: &Place) -> bool {
        match &p.loc {
            Loc::Ro(v) => v.is_str(),
            loc => self.arr_at(loc).map(|a| a.is_str()).unwrap_or(false),
        }
    }

    /// Values of the computed, read-only variables (see `vars::pseudo_var`).
    fn pseudo_value(&mut self, v: &VarRef, table: Option<&str>) -> VmResult<Value> {
        let name = &*v.name;
        let i0 = |vm: &mut Vm| -> VmResult<i64> {
            match v.idx.first() {
                Some(e) => vm.eval_index(e, table, name),
                None => Ok(0),
            }
        };
        Ok(match name {
            // Emuera's RandToken: an argument left out or not above 0 is an
            // error; with 擬似変数RANDの仕様をeramakerに合わせる its
            // CompatiRandToken: 0 gives 0, a negative counts as positive, and
            // the value is a 0-32767 draw modulo the argument
            "RAND" if self.compat_rand => {
                let n = i0(self)?.unsigned_abs().min(i64::MAX as u64) as i64;
                Value::Int(if n == 0 { 0 } else { self.rand(32768) % n })
            }
            "RAND" => {
                if v.idx.is_empty() {
                    return err(em!("Error.OmittedRandArg", "RANDの引数が省略されています", "RAND needs an argument"));
                }
                let n = i0(self)?;
                if n <= 0 {
                    return err(em!("Error.RandArgIsNegative", "RANDの引数に0以下の値({0})が指定されました", "RAND was given a value of 0 or less ({0})", n));
                }
                Value::Int(self.rand(n))
            }
            "CHARANUM" => Value::Int(self.charas.len() as i64),
            "LINECOUNT" => Value::Int(self.con.line_count() as i64),
            "ISTIMEOUT" => Value::Int(self.is_timeout as i64),
            "__INT_MAX__" => Value::Int(i64::MAX),
            "__INT_MIN__" => Value::Int(i64::MIN),
            "WINDOW_TITLE" => Value::Str(self.con.title.clone()),
            // the full rule line DRAWLINE prints, not just its unit
            "DRAWLINESTR" => {
                let unit = if self.con.drawline_str.is_empty() { "-" } else { &self.con.drawline_str };
                Value::Str(crate::console::repeat_to_width(unit, self.con.width))
            }
            "MONEYLABEL" => Value::Str(self.money_label().0),
            "SAVEDATA_TEXT" => self.globals.get("SAVEDATA_TEXT").map(|a| a.get(0)).unwrap_or(Value::Str(String::new())),
            "LASTLOAD_TEXT" | "LASTLOAD_NO" | "LASTLOAD_VERSION" => {
                self.globals.get(name).map(|a| a.get(0)).unwrap_or(if name == "LASTLOAD_TEXT" { Value::Str(String::new()) } else { Value::Int(-1) })
            }
            "GAMEBASE_CODE" | "GAMEBASE_GAMECODE" => Value::Int(self.gb_int("コード")),
            "GAMEBASE_VERSION" => Value::Int(self.gb_int("バージョン")),
            "GAMEBASE_ALLOWVERSION" => Value::Int(self.gb_int("バージョン違い認める")),
            // -1 when GameBase.csv doesn't say (GameBase.DefaultCharacter):
            // eratohoPM adds it when >= 0, and got a second character 0
            "GAMEBASE_DEFAULTCHARA" => Value::Int(self.csv.gamebase.get("最初からいるキャラ").and_then(|s| s.trim().parse().ok()).unwrap_or(-1)),
            "GAMEBASE_NOITEM" => Value::Int(self.gb_int("アイテムなし")),
            "GAMEBASE_AUTHOR" | "GAMEBASE_AUTHER" => Value::Str(self.gb_str("作者")),
            "GAMEBASE_YEAR" => Value::Str(self.gb_str("製作年")),
            "GAMEBASE_TITLE" => Value::Str(self.gb_str("タイトル")),
            "GAMEBASE_INFO" => Value::Str(self.gb_str("追加情報")),
            "CDFLAGNAME1" | "CDFLAGNAME2" => {
                let i = i0(self)?;
                let t = if name.ends_with('1') { "CDFLAG1" } else { "CDFLAG2" };
                Value::Str(self.csv.name_of(t, i).unwrap_or("").to_string())
            }
            n if n.ends_with("NAME") && table_for_var(n).is_some() => {
                let i = i0(self)?;
                Value::Str(self.csv.name_of(table_for_var(n).unwrap(), i).unwrap_or("").to_string())
            }
            _ => return err(format!("pseudo variable {} not implemented", name)),
        })
    }

    fn gb_str(&self, k: &str) -> String {
        self.csv.gamebase.get(k).cloned().unwrap_or_default()
    }
    fn gb_int(&self, k: &str) -> i64 {
        self.csv.gamebase.get(k).and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    }

    // ---------------------------------------------------------- expressions
    /// Evaluate an expression. Integers wrap on overflow, as in C#.
    pub fn eval(&mut self, e: &Expr) -> VmResult<Value> {
        match e {
            Expr::Int(i) => Ok(Value::Int(*i)),
            // (Emuera-Anchor: a literal read with the translate flag is looked
            // up in the line's table)
            Expr::Str(s) => Ok(Value::Str(if self.tr_eval {
                self.tr_by_line(s.clone())
            } else {
                if self.tr_on {
                    self.tr_remember(crate::translate::line_table(self.tr_line), s);
                }
                s.clone()
            })),
            Expr::Empty => Ok(Value::Int(0)),
            Expr::Form(f) => Ok(Value::Str(self.eval_form(f)?)),
            Expr::Var(v) => {
                let x = self.get_var(v)?;
                Ok(if self.tr_eval || self.tr_fold {
                    // (a folded read happened at load in Anchor: no lastRet)
                    self.tr_read(&v.name, x, !self.tr_fold)
                } else {
                    if self.tr_on {
                        self.tr_note(&v.name, &x);
                    }
                    x
                })
            }
            Expr::Call(c) => {
                // a built-in once seen as one isn't looked for among the
                // game's functions again
                if c.2.get() == 2 {
                    return self.builtin_fn(&c.0, &c.1)?.ok_or_else(|| Ctrl::Error(format!("unknown function '{}'", c.0), false));
                }
                if c.2.get() == 0 {
                    c.2.set(if self.prog.funcs.contains_key(&c.0) { 1 } else { 2 });
                }
                self.call_expr(&c.0, &c.1)
            }
            Expr::Unary(op, x) => {
                let v = self.eval(x)?;
                Ok(Value::Int(match op {
                    UnOp::Neg => v.as_int().wrapping_neg(),
                    UnOp::Not => (!v.truthy()) as i64,
                    UnOp::BitNot => !v.as_int(),
                }))
            }
            Expr::Binary(op, a, b) => self.binary(*op, a, b),
            Expr::Ternary(c, a, b) => {
                // (Emuera-Anchor: the branches are read without the
                // translate flag, OperatorMethod.cs:809)
                let tr = std::mem::replace(&mut self.tr_eval, false);
                let r = if self.eval(c)?.truthy() { self.eval(a) } else { self.eval(b) };
                self.tr_eval = tr;
                r
            }
            Expr::IncDec(v, pre, d) => {
                let p = self.locate(v)?;
                let old = self.get_place(&p).as_int();
                let new = old.wrapping_add(*d);
                self.set_place(&p, Value::Int(new))?;
                Ok(Value::Int(if *pre { new } else { old }))
            }
        }
    }

    pub fn eval_int(&mut self, e: &Expr) -> VmResult<i64> {
        Ok(self.eval(e)?.as_int())
    }
    pub fn eval_str(&mut self, e: &Expr) -> VmResult<String> {
        Ok(self.eval(e)?.into_string())
    }

    /// Binary operators. `&&`/`||` short-circuit; if either side is a
    /// string, `+` concatenates, `*` repeats, comparisons compare text.
    fn binary(&mut self, op: BinOp, a: &Expr, b: &Expr) -> VmResult<Value> {
        // Emuera-Anchor: only `+` and string repetition read their operands
        // with the translate flag; comparisons see the original names
        if self.tr_eval && !matches!(op, BinOp::Add | BinOp::Mul) {
            self.tr_eval = false;
            let r = self.binary(op, a, b);
            self.tr_eval = true;
            return r;
        }
        match op {
            BinOp::And => {
                let x = self.eval(a)?.truthy();
                return Ok(Value::Int((x && self.eval(b)?.truthy()) as i64));
            }
            BinOp::Or => {
                let x = self.eval(a)?.truthy();
                return Ok(Value::Int((x || self.eval(b)?.truthy()) as i64));
            }
            // (as in Emuera: `!&` and `!|` stop at a left side that
            // decides, `^^` always reads both)
            BinOp::Nand => {
                let x = self.eval(a)?.truthy();
                return Ok(Value::Int(!(x && self.eval(b)?.truthy()) as i64));
            }
            BinOp::Nor => {
                let x = self.eval(a)?.truthy();
                return Ok(Value::Int(!(x || self.eval(b)?.truthy()) as i64));
            }
            BinOp::Xor => {
                let x = self.eval(a)?.truthy();
                let y = self.eval(b)?.truthy();
                return Ok(Value::Int((x != y) as i64));
            }
            _ => {}
        }
        let x = self.eval(a)?;
        let y = self.eval(b)?;
        if x.is_str() || y.is_str() {
            if op == BinOp::Mul {
                // "abc" * 3
                let (s, n) = match (&x, &y) {
                    (Value::Str(s), v) | (v, Value::Str(s)) => (s.clone(), v.as_int()),
                    _ => unreachable!(),
                };
                return Ok(Value::Str(s.repeat(n.max(0) as usize)));
            }
            let (xs, ys) = (x.as_string(), y.as_string());
            // EEv56 has a quirk: string >= and <= both mean < (strictly less than).
            // EEv56-anontw (Shakes4cc fix) and EEv57 fix this.
            let correct_str_cmp = self.ee_version.correct_string_comparison();
            return Ok(match op {
                BinOp::Add => Value::Str(xs + &ys),
                BinOp::Eq => Value::Int((xs == ys) as i64),
                BinOp::Ne => Value::Int((xs != ys) as i64),
                BinOp::Lt => Value::Int((xs < ys) as i64),
                BinOp::Le => {
                    if correct_str_cmp {
                        Value::Int((xs <= ys) as i64)
                    } else {
                        Value::Int((xs < ys) as i64)
                    }
                }
                BinOp::Gt => Value::Int((xs > ys) as i64),
                BinOp::Ge => {
                    if correct_str_cmp {
                        Value::Int((xs >= ys) as i64)
                    } else {
                        Value::Int((xs < ys) as i64)
                    }
                }
                _ => return err(format!("operator {:?} not valid for strings", op)),
            });
        }
        let (x, y) = (x.as_int(), y.as_int());
        Ok(Value::Int(match op {
            BinOp::Add => x.wrapping_add(y),
            BinOp::Sub => x.wrapping_sub(y),
            BinOp::Mul => x.wrapping_mul(y),
            BinOp::Div => {
                if y == 0 {
                    return err("division by zero");
                }
                x.wrapping_div(y)
            }
            BinOp::Mod => {
                if y == 0 {
                    return err("modulo by zero");
                }
                x.wrapping_rem(y)
            }
            BinOp::Shl => x.wrapping_shl(y as u32),
            BinOp::Shr => x.wrapping_shr(y as u32),
            BinOp::Lt => (x < y) as i64,
            BinOp::Le => (x <= y) as i64,
            BinOp::Gt => (x > y) as i64,
            BinOp::Ge => (x >= y) as i64,
            BinOp::Eq => (x == y) as i64,
            BinOp::Ne => (x != y) as i64,
            BinOp::BitAnd => x & y,
            BinOp::BitOr => x | y,
            BinOp::BitXor => x ^ y,
            _ => unreachable!(),
        }))
    }

    /// Build a FORM string's text.
    pub fn eval_form(&mut self, f: &Form) -> VmResult<String> {
        // a lone literal (common for FORM arguments): no building
        if let [FormPart::Lit(s)] = &f.parts[..] {
            return Ok(s.clone());
        }
        let mut out = String::new();
        self.eval_form_into(f, &mut out)?;
        Ok(out)
    }

    /// Emuera-Anchor: a variable read with the translate flag on
    /// (`Translation.translate`). A CSV name (`TALENTNAME:5`) goes through
    /// its own table's *_TR.csv only; the values of STR, TSTR, SAVESTR,
    /// RESULTS and GLOBALS through Str_TR.csv, as Anchor's
    /// Str1DVariableToken does for all five.
    /// `last`: a successful translation becomes `tr_last` (Anchor's lastRet).
    fn tr_read(&mut self, name: &str, v: Value, last: bool) -> Value {
        let Value::Str(s) = v else { return v };
        let Some(table) = tr_table(name) else { return Value::Str(s) };
        match self.csv.tr.name(table, &s) {
            Some(t) => {
                let t = t.to_string();
                if last {
                    self.tr_last.clone_from(&t);
                }
                Value::Str(t)
            }
            None => Value::Str(s),
        }
    }

    /// Emuera-Anchor: a variable read without the flag; a translatable
    /// name or STR value is remembered ([`Vm::tr_remember`]).
    fn tr_note(&mut self, name: &str, v: &Value) {
        if let (Some(table), Value::Str(s)) = (tr_table(name), v) {
            self.tr_remember(table, s);
        }
    }

    /// Emuera-Anchor's memory (`Translation.translate` with the flag off):
    /// an original read untranslated that `table` translates is
    /// remembered, unless it already is. Anchor drops the oldest once it
    /// holds 20, so 19 stay. Percent values fall back on it
    /// ([`Vm::tr_percent`]).
    fn tr_remember(&mut self, table: &'static str, orig: &str) {
        if self.csv.tr.name(table, orig).is_none() {
            return;
        }
        if !self.tr_memory.iter().any(|(o, t)| *t == table && o == orig) {
            self.tr_memory.push_back((orig.to_string(), table));
        }
        if self.tr_memory.len() >= 20 {
            self.tr_memory.pop_front();
        }
    }

    /// `s` looked up in the table named by the current line's text
    /// (Emuera-Anchor's SingleTerm, `translate::line_byte`).
    fn tr_by_line(&mut self, s: String) -> String {
        match self.csv.tr.by_line(self.tr_line, &s) {
            Some(t) => {
                let t = t.to_string();
                self.tr_last.clone_from(&t);
                t
            }
            None => s,
        }
    }

    /// Emuera-Anchor's percent fallbacks (StrForm.cs FormatPercent,
    /// `Translation.translateALL`) for a `%…%` value read with the flag:
    /// the whole value in ALL_TR; failing that, it stays as it is if it
    /// contains the last translation; else the newest remembered original
    /// found in it is replaced by its translation; else the value with its
    /// digits, 【】[]『』 and LV removed is looked up in ALL_TR and replaced
    /// within it.
    fn tr_percent(&mut self, s: String) -> String {
        let tr = &self.csv.tr;
        if let Some(t) = tr.all(&s) {
            self.tr_last.clone_from(t);
            if *t != s {
                return t.clone();
            }
        }
        if s.is_empty() || (!self.tr_last.is_empty() && s.contains(self.tr_last.as_str())) {
            return s;
        }
        if let Some((o, t)) = self.tr_memory.iter().rev().find(|(o, _)| s.contains(o.as_str())) {
            if let Some(tl) = tr.name(t, o) {
                return s.replace(o.as_str(), tl);
            }
        }
        if tr.has_all() {
            // .NET's \d: ASCII and full-width digits here
            let mut k: String = s.chars().filter(|c| !c.is_ascii_digit() && !('０'..='９').contains(c)).collect();
            for cut in ["【", "】", "[", "]", "LV", "『", "』"] {
                k = k.replace(cut, "");
            }
            if !k.is_empty() {
                if let Some(t) = tr.all(&k) {
                    return s.replace(k.as_str(), t);
                }
            }
        }
        s
    }

    /// Emuera-Anchor: a constant marked by the parser (`__TRCONST`, see
    /// `translate.rs`), evaluated as Anchor folded it when loading: CSV
    /// names in it come out through their own table, all of them under an
    /// operator, a function or a FORM, a bare one only when it is itself
    /// an operator's or function's argument (`arg`). Read with the flag,
    /// the folded text is then looked up in the line's table.
    pub(crate) fn tr_const(&mut self, e: &Expr, arg: bool) -> VmResult<Value> {
        let flagged = std::mem::replace(&mut self.tr_eval, false);
        let v = match e {
            Expr::Var(v) => {
                let x = self.get_var(v)?;
                if arg {
                    self.tr_read(&v.name, x, false)
                } else {
                    x
                }
            }
            _ => {
                let fold = std::mem::replace(&mut self.tr_fold, true);
                let r = self.eval(e);
                self.tr_fold = fold;
                r?
            }
        };
        self.tr_eval = flagged;
        Ok(match v {
            Value::Str(s) if flagged => Value::Str(self.tr_by_line(s)),
            Value::Str(s) => {
                self.tr_remember(crate::translate::line_table(self.tr_line), &s);
                Value::Str(s)
            }
            v => v,
        })
    }

    /// Append a FORM string. Emuera-Anchor's FormatPercent: a `%…%` with a
    /// width is read with the translate flag whatever the statement, and a
    /// `%…%` read with the flag gets the percent fallbacks
    /// ([`Vm::tr_percent`]), except on a RETURNF line or when it is a
    /// constant, which Anchor folded into the text at load. Widths pad the
    /// translated text.
    fn eval_form_into(&mut self, f: &Form, out: &mut String) -> VmResult<()> {
        use std::fmt::Write as _;
        for p in &f.parts {
            match p {
                FormPart::Lit(s) => out.push_str(s),
                FormPart::Str(e, w, a) | FormPart::Int(e, w, a) => {
                    let pct = matches!(p, FormPart::Str(..));
                    let keep = self.tr_eval;
                    let flagged = keep || (pct && w.is_some() && self.tr_on);
                    let folded = flagged && crate::translate::is_const(e);
                    self.tr_eval = flagged && !folded;
                    let v = self.eval(e);
                    self.tr_eval = keep;
                    let mut v = v?;
                    if pct && flagged && !folded && self.tr_line & crate::translate::LINE_RETURNF == 0 {
                        if let Value::Str(s) = v {
                            v = Value::Str(self.tr_percent(s));
                        }
                    }
                    match w {
                        Some(w) => {
                            let w = self.eval_int(w)?.max(0) as usize;
                            out.push_str(&pad(&v.into_string(), w, *a));
                        }
                        None => match v {
                            Value::Int(i) => {
                                let _ = write!(out, "{}", i);
                            }
                            Value::Str(s) => out.push_str(&s),
                        },
                    }
                }
                FormPart::Cond(cab) => {
                    // (Emuera-Anchor: `\@ ? # \@` reads its branches without
                    // the translate flag, StrForm.cs FormatYenAt)
                    let (c, a, b) = &**cab;
                    let tr = std::mem::replace(&mut self.tr_eval, false);
                    if self.eval(c)?.truthy() {
                        self.eval_form_into(a, out)?;
                    } else {
                        self.eval_form_into(b, out)?;
                    }
                    self.tr_eval = tr;
                }
            }
        }
        Ok(())
    }

    /// A call inside an expression: user functions first, then built-ins.
    /// A user function that returns nothing yields 0 / "".
    pub(crate) fn call_expr(&mut self, name: &str, args: &[Expr]) -> VmResult<Value> {
        if let Some(fs) = self.prog.funcs.get(name) {
            let f = fs[0].clone();
            // Emuera-Anchor: the arguments are read without the translate
            // flag and the body runs with the caller's (Process.GetValue →
            // runScriptProc(translate)); both come back whatever happens
            let (run, eval, line) = (self.tr_run, self.tr_eval, self.tr_line);
            self.tr_eval = false;
            let returns_str = f.returns_str;
            let r = self.call_args(&f, args).and_then(|(vals, refs)| {
                self.pending_refs = refs;
                self.tr_run = eval;
                self.call_func(f, vals)
            });
            (self.tr_run, self.tr_eval, self.tr_line) = (run, eval, line);
            return Ok(r?.unwrap_or(if returns_str { Value::Str(String::new()) } else { Value::Int(0) }));
        }
        match self.builtin_fn(name, args)? {
            Some(v) => Ok(v),
            None => err(format!("unknown function '{}'", name)),
        }
    }

    // ------------------------------------------------------------ functions
    pub fn has_func(&self, name: &str) -> bool {
        self.prog.funcs.contains_key(name)
    }

    /// Call a function or event by name. Returns Ok(false) if it doesn't exist.
    /// Only the event functions run every definition; any other name defined
    /// twice runs its first (Emuera's LabelDictionary.SortLabels: eraAL-K
    /// has two files defining the same skill's functions).
    pub fn call_name(&mut self, name: &str, args: Vec<Option<Value>>) -> VmResult<bool> {
        let fs = match self.prog.funcs.get(name) {
            None => return Ok(false),
            Some(fs) if fs.len() == 1 || !is_event_name(name) => {
                let f = fs[0].clone();
                self.call_func(f, args)?;
                return Ok(true);
            }
            Some(fs) => fs.to_vec(),
        };
        // event function: #ONLY, then #PRI, normal, #LATER; #SINGLE stops
        if let Some(only) = fs.iter().find(|f| f.only) {
            self.call_func(only.clone(), args)?;
            return Ok(true);
        }
        let mut ordered = fs;
        ordered.sort_by_key(|f| f.order);
        // A BEGIN ends only the definition it runs in, as a RETURN 0 would:
        // the next ones (#LATER…) still run, and the BEGIN happens once they
        // are done; the last BEGIN wins (Emuera's ProcessState.Return and
        // BEGIN_Instruction). AnonTW's @EVENTTURNEND ends with BEGIN SHOP.
        // The engine's own jumps (Ctrl::Begin: loads, title hotkey) stop at once.
        let mut begin = None;
        for f in ordered {
            match self.call_func(f.clone(), args.clone()) {
                Ok(_) => {}
                Err(Ctrl::ScriptBegin(state)) => {
                    begin = Some(state);
                    continue;
                }
                Err(e) => return Err(e),
            }
            if f.single {
                break;
            }
        }
        match begin {
            Some(state) => Err(Ctrl::ScriptBegin(state)),
            None => Ok(true),
        }
    }

    /// Evaluate call arguments; `#DIM REF` parameters instead resolve the
    /// caller's variable. Store the refs in `pending_refs` right before the
    /// call (not earlier: argument expressions may make calls of their own).
    fn call_args(&mut self, f: &Function, args: &[Expr]) -> VmResult<(Vec<Option<Value>>, Vec<(String, Loc)>)> {
        let mut vals = Vec::with_capacity(args.len());
        let mut refs = Vec::new();
        // (only a variable can be passed to a REF parameter)
        let body = args.iter().any(|a| matches!(a, Expr::Var(_))).then(|| f.body());
        for (i, a) in args.iter().enumerate() {
            let p = f.params.get(i).map(|p| &p.target.name);
            let is_ref = body.as_ref().is_some_and(|b| !b.dims.is_empty() && p.is_some_and(|n| b.dims.iter().any(|d| d.is_ref && *d.name == **n)));
            if let (true, Expr::Var(v)) = (is_ref, a) {
                let top = self.frames.len().saturating_sub(1);
                let loc = match self.locate(&VarRef::new(v.name.clone(), vec![]))?.loc {
                    Loc::Frame(n) => Loc::FrameAt(top, n),
                    l => l,
                };
                refs.push((p.unwrap().to_string(), loc));
                vals.push(None);
                continue;
            }
            vals.push(match a {
                Expr::Empty => None,
                e => Some(self.eval(e)?),
            });
        }
        Ok((vals, refs))
    }

    /// Run one function: set up its frame (DYNAMIC privates, REF aliases
    /// from `pending_refs`), bind parameters, execute, pop. Returns the
    /// RETURNF value, if any.
    pub fn call_func(&mut self, f: Rc<Function>, args: Vec<Option<Value>>) -> VmResult<Option<Value>> {
        // lines printed while a character's dialogue runs are dialog
        let kojo = self.con.in_kojo;
        self.con.in_kojo |= f.kojo;
        let r = self.call_func_in(f, args);
        self.con.in_kojo = kojo;
        r
    }

    fn call_func_in(&mut self, f: Rc<Function>, mut args: Vec<Option<Value>>) -> VmResult<Option<Value>> {
        let refs: HashMap<String, Loc> =
            if self.pending_refs.is_empty() { HashMap::default() } else { std::mem::take(&mut self.pending_refs).into_iter().collect() };
        if prof::ON.load(std::sync::atomic::Ordering::Relaxed) {
            prof::enter(&f);
        }
        // debugging aid: EMUERA_TRACE=<substring of function name>
        if let Some(t) = &self.trace {
            if f.name.contains(t.as_str()) {
                eprintln!("trace {:8.3}s: {}@{} args={:?} CHARANUM={}", trace_clock(), "  ".repeat(self.frames.len()), f.name, args, self.charas.len());
            }
        }
        // Debugger: function entry hook
        if debugger::debug_enabled() {
            let depth = self.frames.len();
            self.debugger.on_function_enter(depth);
        }
        if self.frames.len() >= max_depth() {
            return err("call stack overflow");
        }
        // (compiled on its first call: report what didn't parse)
        let body = f.body();
        self.calls += 1;
        if body.used.swap(self.calls, std::sync::atomic::Ordering::Relaxed) == 0 && f.lazy.is_some() {
            self.code_bytes += body.approx_bytes();
        }
        if crate::parser::LAZY_ERRORS.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(l) = &f.lazy {
                for e in l.take_errors() {
                    self.warn(&format!("parse: {}", e));
                }
            }
        }
        // allocate private (non-static) dims in the caller context
        let mut vars = HashMap::default();
        for d in &body.dims {
            if !d.is_static {
                let a = self.make_dim(d)?;
                vars.insert(d.name.clone(), a);
            }
        }
        let slots = vec![Slot::None; body.n_slots];
        self.frames.push(Frame { func: f.clone(), body: body.clone(), pc: 0, vars, slots, refs });
        // bind parameters
        for (i, p) in f.params.iter().enumerate() {
            // (moved out: the arguments aren't used again)
            let v = match args.get_mut(i).and_then(|a| a.take()) {
                // a value passed: its type checked as Emuera's
                // UserDefinedFunctionArgument does, into the place found once
                Some(v) if !matches!(&*p.target.name, "WINDOW_TITLE" | "DRAWLINESTR" | "SAVEDATA_TEXT") => {
                    let r = self.locate(&p.target).and_then(|place| {
                        let v = match (self.place_is_str(&place), v) {
                            (false, Value::Str(_)) => return err(em!(
                                    "Error.CanNotConvertStrToInt",
                                    "\"@{0}\"の{1}番目の引数を文字列型から整数型に変換できません",
                                    "argument {1} of \"@{0}\" can't be turned from text into a number",
                                    f.name,
                                    i + 1
                                )),
                            (true, Value::Int(_)) if !self.cfg.bool("ユーザー関数の引数に自動的にTOSTRを補完する") => {
                                return err(format!(
                                    "\"@{}\"の{}番目の引数を整数型から文字列型に変換できません(この警告は互換性オプション「ユーザー関数の引数に自動的にTOSTRを補完する」により無視できます)",
                                    f.name,
                                    i + 1
                                ));
                            }
                            (true, Value::Int(n)) => Value::Str(n.to_string()),
                            (_, v) => v,
                        };
                        self.set_place(&place, v)
                    });
                    if let Err(e) = r {
                        self.frames.pop();
                        return Err(e);
                    }
                    None
                }
                Some(v) => Some(v),
                None => match &p.default {
                    Some(e) => match self.eval(e) {
                        Ok(v) => Some(v),
                        Err(e) => {
                            self.frames.pop();
                            return Err(e);
                        }
                    },
                    // no declared default: ARG/ARGS/private params get 0 / ""
                    // (Emuera's implicit default), never the previous call's value
                    None => {
                        let n = &*p.target.name;
                        let is_param_var = matches!(n, "ARG" | "ARGS") || body.dims.iter().any(|d| d.name == n && !d.is_ref);
                        if is_param_var {
                            match self.var_is_str(&p.target) {
                                Ok(true) => Some(Value::Str(String::new())),
                                Ok(false) => Some(Value::Int(0)),
                                Err(e) => {
                                    self.frames.pop();
                                    return Err(e);
                                }
                            }
                        } else if !self.cfg.bool("ユーザー関数の全ての引数の省略を許可する") && !body.dims.iter().any(|d| d.name == n && d.is_ref)
                        {
                            // another variable as a parameter has no default:
                            // omitting it is Emuera's error unless allowed
                            self.frames.pop();
                            return err(format!(
                                "\"@{}\"の{}番目の引数は省略できません(この警告は互換性オプション「ユーザー関数の全ての引数の省略を許可する」により無視できます)",
                                f.name,
                                i + 1
                            ));
                        } else {
                            None
                        }
                    }
                },
            };
            if let Some(v) = v {
                if let Err(e) = self.set_var(&p.target, v) {
                    self.frames.pop();
                    return Err(e);
                }
            }
        }
        if args.len() > f.params.len() && args[f.params.len()..].iter().any(|a| a.is_some()) {
            self.warn(&format!("@{}: too many arguments", f.name));
        }
        let r = self.exec();
        let depth_after_pop = self.frames.len();
        self.frames.pop();
        self.drop_if_huge(&f);
        // Debugger: function exit hook
        if debugger::debug_enabled() {
            self.debugger.on_function_exit(depth_after_pop);
        }
        if prof::ON.load(std::sync::atomic::Ordering::Relaxed) {
            match self.frames.last() {
                Some(fr) => prof::enter(&fr.func),
                None => prof::CUR.store(0, std::sync::atomic::Ordering::Relaxed),
            }
        }
        if let (Some(t), Ok(v)) = (&self.trace, &r) {
            if f.name.contains(t.as_str()) {
                eprintln!("trace {:8.3}s: {}<- @{} = {:?}", trace_clock(), "  ".repeat(self.frames.len()), f.name, v);
            }
        }
        r
    }

    /// A huge function that has just returned for the first time (pops-tw's
    /// @CREATE_NAME_LIST fills name lists at the title: 170,000 lines, about
    /// 50 MB compiled, run once) lets its code go at once, rather than
    /// holding it until the code budget runs out; if it is called again it
    /// is compiled again and kept like any other.
    fn drop_if_huge(&mut self, f: &Rc<Function>) {
        const HUGE: usize = 4 << 20;
        if f.lazy.is_none() {
            return;
        }
        let Some(bytes) = f.body.get().map(|b| b.approx_bytes()) else { return };
        if bytes < HUGE || self.frames.iter().any(|fr| Rc::ptr_eq(&fr.func, f)) || !self.big_dropped.insert(Rc::as_ptr(f) as usize) {
            return;
        }
        // SAFETY: the program runs on this thread alone
        if unsafe { f.body.clear() } {
            self.code_bytes = self.code_bytes.saturating_sub(bytes);
            crate::sys::trim_memory();
        }
    }

    /// Keep compiled function bodies within `code_budget`: drop those
    /// called longest ago (not running now); they're compiled again from
    /// their files when next called. Big games run a few huge functions
    /// once (pops-tw fills its name lists with 170000 lines at the title).
    fn trim_code(&mut self) {
        if self.code_bytes <= self.code_budget {
            return;
        }
        use std::sync::atomic::Ordering::Relaxed;
        let mut lru: Vec<(u64, usize, Rc<Function>)> = Vec::new();
        for f in self.prog.funcs.made() {
            if f.lazy.is_none() || self.frames.iter().any(|fr| Rc::ptr_eq(&fr.func, f)) {
                continue;
            }
            if let Some(b) = f.body.get() {
                let used = b.used.load(Relaxed);
                if used != 0 {
                    lru.push((used, b.approx_bytes(), f.clone()));
                }
            }
        }
        lru.sort_unstable_by_key(|e| e.0);
        for (_, bytes, f) in lru {
            if self.code_bytes <= self.code_budget * 3 / 4 {
                break;
            }
            // SAFETY: the program runs on this thread alone
            if unsafe { f.body.clear() } {
                self.code_bytes = self.code_bytes.saturating_sub(bytes);
            }
        }
    }

    /// Prefix an error with "file:line: @FUNC:" the first time it passes
    /// through a frame, so messages point at the failing ERB line.
    fn located(&self, e: Ctrl, f: &Function, body: &Body, pc: usize) -> Ctrl {
        match e {
            Ctrl::Error(m, false) => {
                let (file, line) = body.lines.get(pc).copied().unwrap_or((f.file, f.line));
                let path = |file: u32| self.prog.files.get(file as usize).cloned().unwrap_or_default();
                let mut msg = format!("{}:{}: @{}: {}", path(file), line, f.name, m);
                // as Emuera: the function, then the calls that led here
                // (innermost first); the line itself is added when the
                // error is shown (see `run`)
                msg += &format!("\nCurrent function: @{} ({}:{})", f.name, path(f.file), f.line);
                let callers = self.frames.len().saturating_sub(1);
                if callers > 0 {
                    msg += "\nCall stack:";
                    const SHOWN: usize = 24;
                    for (k, fr) in self.frames[..callers].iter().rev().enumerate() {
                        if k == SHOWN {
                            msg += &format!("\n  … {} more", callers - SHOWN);
                            break;
                        }
                        let (file, line) = fr.body.lines.get(fr.pc.saturating_sub(1)).copied().unwrap_or((fr.func.file, fr.func.line));
                        msg += &format!("\n  {}:{} (in @{})", path(file), line, fr.func.name);
                    }
                }
                Ctrl::Error(msg, true)
            }
            e => e,
        }
    }

    /// Line `n` of a game file as it is on disk now, for error reports.
    pub fn source_line(&self, rel: &str, n: u32) -> Option<String> {
        let raw = std::fs::read(self.game_dir.join(rel)).ok()?;
        let text = crate::loader::decode(&raw);
        text.lines().nth((n as usize).checked_sub(1)?).map(|l| l.trim_start_matches('\u{feff}').to_string())
    }

    /// The instruction loop of the innermost frame.
    fn exec(&mut self) -> VmResult<Option<Value>> {
        // a frame's function never changes while it runs: take it once
        let f = self.frames.last().unwrap().func.clone();
        let body = self.frames.last().unwrap().body.clone();
        loop {
            let pc = self.frames.last().unwrap().pc;
            if pc >= body.code.len() {
                return Ok(None);
            }
            self.frames.last_mut().unwrap().pc = pc + 1;
            if self.con.track_src {
                if let Some(&p) = body.lines.get(pc) {
                    self.con.src = p;
                }
            }
            self.ticks = self.ticks.wrapping_add(1);
            if self.ticks & 0xFFF == 0 {
                if let Err(e) = self.tick() {
                    return Err(self.located(e, &f, &body, pc));
                }
            }
            // Debugger: check for breakpoints / step mode before executing
            if debugger::debug_enabled() {
                let frame_depth = self.frames.len();
                let func_name = &f.name;
                let (file_name, line) =
                    body.lines.get(pc).copied().and_then(|(fi, ln)| self.prog.files.get(fi as usize).map(|f| (f.as_str(), ln))).unwrap_or(("", 0));

                if let Some(reason) = self.debugger.should_stop_at(frame_depth, func_name, &body, pc, Some(file_name), Some(line)) {
                    // Set step_frame_depth for step over/out
                    match reason {
                        debugger::StopReason::Step(debugger::StepMode::Over) | debugger::StopReason::Step(debugger::StepMode::Out) => {
                            self.debugger.set_step_frame_depth(frame_depth);
                        }
                        _ => {}
                    }

                    // Handle multi-step: if step_count > 0, decrement and continue without REPL
                    if self.debugger.step_count() > 0 {
                        if self.debugger.decrement_step_count() {
                            // More steps remaining, continue without REPL
                            // For step over/out, we still need to set frame depth
                            if matches!(self.debugger.step_mode(), debugger::StepMode::Over | debugger::StepMode::Out) {
                                self.debugger.set_step_frame_depth(frame_depth);
                            }
                        } else {
                            // Last step, enter REPL
                            // Print watches before entering REPL (evaluate them now)
                            if self.debugger.verbose {
                                eprintln!("\n=== Debugger stopped: {:?} ===", reason);
                                // Print location
                                if let Some(&(file_idx, line)) = body.lines.get(pc) {
                                    let file = self.prog.files.get(file_idx as usize).cloned().unwrap_or_default();
                                    if let Some(src) = self.source_line(&file, line) {
                                        eprintln!("  {}:{}: {}", file, line, src.trim());
                                    } else {
                                        eprintln!("  {}:{} (source unavailable)", file, line);
                                    }
                                }
                                eprintln!("  @{} (pc={})", func_name, pc);
                                // Print watches - collect first to avoid borrow conflict
                                let watches: Vec<String> = self.debugger.watch_exprs().to_vec();
                                for (i, expr) in watches.iter().enumerate() {
                                    let var_ref = VarRef::new(expr.as_str().into(), vec![]);
                                    match self.get_var(&var_ref) {
                                        Ok(v) => eprintln!("    [{}] {} = {:?}", i, expr, v),
                                        Err(e) => eprintln!("    [{}] {} = <error: {:?}>", i, expr, e),
                                    }
                                }
                            }

                            // Enter REPL
                            self.run_debugger_repl(reason)?;
                        }
                    } else {
                        // Normal single step or breakpoint, enter REPL
                        // Print watches before entering REPL (evaluate them now)
                        if self.debugger.verbose {
                            eprintln!("\n=== Debugger stopped: {:?} ===", reason);
                            // Print location
                            if let Some(&(file_idx, line)) = body.lines.get(pc) {
                                let file = self.prog.files.get(file_idx as usize).cloned().unwrap_or_default();
                                if let Some(src) = self.source_line(&file, line) {
                                    eprintln!("  {}:{}: {}", file, line, src.trim());
                                } else {
                                    eprintln!("  {}:{} (source unavailable)", file, line);
                                }
                            }
                            eprintln!("  @{} (pc={})", func_name, pc);
                            // Print watches - collect first to avoid borrow conflict
                            let watches: Vec<String> = self.debugger.watch_exprs().to_vec();
                            for (i, expr) in watches.iter().enumerate() {
                                let var_ref = VarRef::new(expr.as_str().into(), vec![]);
                                match self.get_var(&var_ref) {
                                    Ok(v) => eprintln!("    [{}] {} = {:?}", i, expr, v),
                                    Err(e) => eprintln!("    [{}] {} = <error: {:?}>", i, expr, e),
                                }
                            }
                        }

                        // Enter REPL
                        self.run_debugger_repl(reason)?;
                    }
                }
            }
            let r = self.step(&body, pc);
            // (and off again after it, for whatever the engine evaluates next)
            self.tr_eval = false;
            match r {
                Ok(None) => {}
                Ok(Some(ret)) => return Ok(ret),
                Err(e) => return Err(self.located(e, &f, &body, pc)),
            }
        }
    }

    fn set_pc(&mut self, pc: usize) {
        self.frames.last_mut().unwrap().pc = pc;
    }

    /// Run the debugger REPL loop.
    fn run_debugger_repl(&mut self, reason: debugger::StopReason) -> VmResult<()> {
        use crate::vm::debugger::{DebugCommand, ReplAction};

        // Print stop reason and location
        if self.debugger.verbose {
            eprintln!("\n=== Debugger stopped: {:?} ===", reason);
            // Print location
            let frame = self.frames.last().unwrap();
            let f = &frame.func;
            let body = &frame.body;
            let pc = frame.pc;
            if let Some(&(file_idx, line)) = body.lines.get(pc) {
                let file = self.prog.files.get(file_idx as usize).cloned().unwrap_or_default();
                if let Some(src) = self.source_line(&file, line) {
                    eprintln!("  {}:{}: {}", file, line, src.trim());
                } else {
                    eprintln!("  {}:{} (source unavailable)", file, line);
                }
            }
            eprintln!("  @{} (pc={})", f.name, pc);
            // Print watches
            let watches: Vec<String> = self.debugger.watch_exprs().to_vec();
            for (i, expr) in watches.iter().enumerate() {
                let var_ref = VarRef::new(expr.as_str().into(), vec![]);
                match self.get_var(&var_ref) {
                    Ok(v) => eprintln!("    [{}] {} = {:?}", i, expr, v),
                    Err(e) => eprintln!("    [{}] {} = <error: {:?}>", i, expr, e),
                }
            }
        }

        loop {
            // Read command via frontend (handles TUI/Headless correctly)
            let line = self.fe.debugger_input(&mut self.con, &mut self.res, "(emu-debug)> ");
            if line.is_empty() {
                // EOF or empty - treat as quit or repeat last command
                if line.is_empty() && self.fe.is_fullscreen() {
                    // In TUI, empty might mean just Enter - repeat last command (step into)
                    self.debugger.set_step_mode(debugger::StepMode::Into);
                    break;
                }
                return Err(Ctrl::Quit);
            }

            let cmd = self.debugger.parse_command(&line);

            // Try to execute simple commands first
            if let Some(action) = self.debugger.execute_simple_command(cmd.clone()) {
                match action {
                    ReplAction::Continue => break,
                    ReplAction::Quit => return Err(Ctrl::Quit),
                    ReplAction::Stay => continue,
                }
            }

            // Handle commands that need VM access
            match cmd {
                DebugCommand::Backtrace => {
                    self.print_backtrace();
                }
                DebugCommand::Print(expr) => {
                    let var_ref = VarRef::new(expr.as_str().into(), vec![]);
                    match self.get_var(&var_ref) {
                        Ok(v) => eprintln!("{} = {:?}", expr, v),
                        Err(e) => eprintln!("Error: {:?}", e),
                    }
                }
                DebugCommand::InfoLocals => {
                    self.print_locals();
                }
                DebugCommand::InfoGlobals => {
                    self.print_globals();
                }
                DebugCommand::InfoFrame => {
                    self.print_frame_info();
                }
                DebugCommand::Help => {
                    self.debugger.print_help();
                }
                DebugCommand::Quit => return Err(Ctrl::Quit),
                // These are handled by execute_simple_command
                DebugCommand::Continue
                | DebugCommand::StepInto(_)
                | DebugCommand::StepOver(_)
                | DebugCommand::StepOut(_)
                | DebugCommand::Watch(_)
                | DebugCommand::Unwatch(_)
                | DebugCommand::Breakpoint(_)
                | DebugCommand::ClearBreakpoint(_)
                | DebugCommand::ListBreakpoints
                | DebugCommand::ListWatch => {
                    // Should not reach here
                }
            }
        }

        // Set step_frame_depth for step over/out
        if matches!(self.debugger.step_mode(), debugger::StepMode::Over | debugger::StepMode::Out) {
            self.debugger.set_step_frame_depth(self.frames.len());
        }

        Ok(())
    }

    fn print_backtrace(&self) {
        eprintln!("Backtrace:");
        for (i, frame) in self.frames.iter().enumerate().rev() {
            let f = &frame.func;
            let body = &frame.body;
            let pc = frame.pc;
            let loc = body.lines.get(pc).copied().and_then(|(fi, ln)| self.prog.files.get(fi as usize).map(|f| (f.as_str(), ln)));
            if let Some((file, line)) = loc {
                eprintln!("  #{}: @{} ({}:{}) pc={}", i, f.name, file, line, pc);
            } else {
                eprintln!("  #{}: @{} pc={}", i, f.name, pc);
            }
        }
    }

    fn print_locals(&mut self) {
        // Clone the data we need from the frame to avoid borrow conflict
        let (func_name, params): (String, Vec<Rc<VarRef>>) = {
            let frame = self.frames.last().unwrap();
            let f = &frame.func;
            (f.name.to_string(), f.params.iter().map(|p| p.target.clone()).collect())
        };
        eprintln!("Locals in @{}:", func_name);
        // Print function parameters
        for param in &params {
            if let Ok(v) = self.get_var(&VarRef::new(param.name.clone(), vec![])) {
                eprintln!("  {} (param) = {:?}", param.name, v);
            }
        }
        // Print LOCAL/STATIC variables (slots), DYNAMIC variables, REF parameters
        let frame = self.frames.last().unwrap();
        for (i, slot) in frame.slots.iter().enumerate() {
            if !matches!(slot, Slot::None) {
                eprintln!("  slot[{}] = {:?}", i, slot);
            }
        }
        for (name, val) in &frame.vars {
            eprintln!("  {} (dynamic) = {:?}", name, val);
        }
        for (name, loc) in &frame.refs {
            eprintln!("  {} (ref) = {:?}", name, loc);
        }
    }

    fn print_globals(&self) {
        eprintln!("Globals:");
        // Print global variables from the VM's global storage
        for (name, arr) in self.globals.iter() {
            eprintln!("  {} = {:?}", name, arr);
        }
    }

    fn print_frame_info(&self) {
        let frame = self.frames.last().unwrap();
        let f = &frame.func;
        let body = &frame.body;
        let pc = frame.pc;
        eprintln!("Frame: @{}", f.name);
        eprintln!("  PC: {}", pc);
        eprintln!("  Params: {}", f.params.len());
        eprintln!("  Slots: {}", frame.slots.len());
        eprintln!("  Dynamic vars: {}", frame.vars.len());
        eprintln!("  Refs: {}", frame.refs.len());
        if let Some(&(file_idx, line)) = body.lines.get(pc) {
            let file = self.prog.files.get(file_idx as usize).cloned().unwrap_or_default();
            eprintln!("  Source: {}:{}", file, line);
        }
    }

    /// The function / label name of a CALL/GOTO target.
    fn resolve_target(&mut self, t: &CallTarget) -> VmResult<String> {
        Ok(match t {
            CallTarget::Static(s) => s.clone(),
            CallTarget::Form(f) => self.eval_form(f)?.trim().to_uppercase(),
        })
    }

    /// Execute one instruction. Ok(Some(x)) means the function returns x.
    fn step(&mut self, body: &Body, pc: usize) -> VmResult<Option<Option<Value>>> {
        // the translate flag is set by the statements below that pass it
        // on, and cleared for every other one (an error can't leave it on)
        self.tr_eval = false;
        if let Some(&t) = body.tr_line.get(pc) {
            self.tr_line = t;
        }
        // (whether a constant argument is printed / stored as folded)
        let folded_arg = self.tr_line & crate::translate::LINE_CONST != 0;
        match &body.code[pc] {
            Instr::BadLine(msg, fatal) => {
                if *fatal || self.strict {
                    return err(format!("line failed to parse: {}", msg));
                }
                self.warn(&format!("skipped unparsed line: {}", msg));
            }
            Instr::Print(content, fl) => {
                // Emuera-Anchor: the PRINT family reads with the translate
                // flag, but plain `PRINT text` and a constant PRINTFORM print
                // as folded (ConstStr). PRINTPLAIN always reads with it, its
                // constant too (Process.ScriptProc.cs:146), which looks the
                // whole text up in the line's table.
                let plain = fl.plain && self.csv.tr.active();
                self.tr_eval = plain || (self.tr_run && !folded_arg);
                let s = match content {
                    PrintContent::Raw(s) if plain => self.tr_by_line(s.clone()),
                    PrintContent::Raw(s) => s.clone(),
                    PrintContent::Form(fm) if plain && folded_arg => {
                        self.tr_eval = false;
                        let s = self.eval_form(fm)?;
                        self.tr_by_line(s)
                    }
                    PrintContent::Form(fm) => self.eval_form(fm)?,
                    PrintContent::Expr(e) => self.eval_str(e)?,
                    PrintContent::Exprs(es) => {
                        let mut s = String::new();
                        for e in es {
                            s.push_str(&self.eval(e)?.into_string());
                        }
                        s
                    }
                };
                self.do_print(&s, *fl)?;
            }
            Instr::PrintData(entries, fl) => {
                if !entries.is_empty() {
                    let k = self.rand(entries.len() as i64) as usize;
                    let lines = entries[k].clone();
                    let mut first = true;
                    let mut text = String::new();
                    self.tr_eval = self.tr_run;
                    for l in &lines {
                        if !first {
                            text.push('\n');
                        }
                        first = false;
                        self.eval_form_into(l, &mut text)?;
                    }
                    self.do_print(&text, *fl)?;
                }
            }
            Instr::StrData(var, entries) => {
                if !entries.is_empty() {
                    let k = self.rand(entries.len() as i64) as usize;
                    let mut text = String::new();
                    for (i, l) in entries[k].iter().enumerate() {
                        if i > 0 {
                            text.push('\n');
                        }
                        text.push_str(&self.eval_form(l)?);
                    }
                    match var {
                        Some(v) => self.set_var(v, Value::Str(text))?,
                        None => self.set_results(text),
                    }
                }
            }
            Instr::Assign(v, op, rhs) => self.assign(v, *op, rhs)?,
            Instr::AssignForm(v, op, form) => {
                // (Emuera-Anchor: a string assignment stores what it reads
                // with the translate flag, `+=` as `X = X + text`; a constant
                // as folded)
                self.tr_eval = self.tr_run && !folded_arg;
                let s = self.eval_form(form)?;
                let p = self.locate(v)?;
                let new = match op {
                    AsgOp::Add => {
                        let old = self.get_place(&p);
                        let old = if self.tr_eval { self.tr_read(&v.name, old, true) } else { old };
                        old.into_string() + &s
                    }
                    _ => s,
                };
                self.store(v, &p, Value::Str(new))?;
            }
            Instr::Eval(e) => {
                self.eval(e)?;
            }
            Instr::Jump(t) => self.set_pc(*t),
            Instr::JumpIfNot(c, t) => {
                if !self.eval(c)?.truthy() {
                    self.set_pc(*t);
                }
            }
            Instr::ForBegin(fb) => {
                let ForBegin { var, start, end, step, slot, exit } = &**fb;
                let s = self.eval_int(start)?;
                let e = self.eval_int(end)?;
                let st = match step {
                    Some(x) => self.eval_int(x)?,
                    None => 1,
                };
                self.set_var(var, Value::Int(s))?;
                self.frames.last_mut().unwrap().slots[*slot] = Slot::For(e, st);
                if !for_cond(s, e, st) {
                    self.set_pc(*exit);
                }
            }
            Instr::ForNext { var, slot, body } => {
                let (e, st) = match self.frames.last().unwrap().slots[*slot] {
                    Slot::For(e, st) => (e, st),
                    _ => (0, 1),
                };
                let p = self.locate(var)?;
                let v = self.get_place(&p).as_int() + st;
                self.set_place(&p, Value::Int(v))?;
                if for_cond(v, e, st) {
                    self.set_pc(*body);
                }
            }
            Instr::ForBreak { var, slot, exit } => {
                let (_, st) = match self.frames.last().unwrap().slots[*slot] {
                    Slot::For(e, st) => (e, st),
                    _ => (0, 1),
                };
                let p = self.locate(var)?;
                let v = self.get_place(&p).as_int() + st;
                self.set_place(&p, Value::Int(v))?;
                self.set_pc(*exit);
            }
            Instr::SelectEval(e, slot, table) => {
                let v = self.eval(e)?;
                // literal CASEs: straight to the matching one (same result as
                // testing them in order: the first match wins)
                let at = self.frames.last().unwrap().pc.saturating_sub(1);
                let jump = table
                    .get_or_init(|| {
                        let mut lit = |e: &Expr| -> Option<Value> {
                            match e {
                                Expr::Str(s) => Some(Value::Str(s.clone())),
                                Expr::Int(i) => Some(Value::Int(*i)),
                                // a CONST scalar: fixed for the program's life
                                Expr::Var(v) if v.idx.is_empty() && self.is_const_scalar(&v.name) => self.get_var(v).ok(),
                                _ => None,
                            }
                        };
                        CaseTable::build(&body.code, at, *slot, &mut lit)
                    })
                    .as_ref()
                    .and_then(|t| match &v {
                        Value::Str(s) if t.ints.is_empty() => Some(t.strs.get(s.as_str()).copied().unwrap_or(t.default)),
                        Value::Int(i) if t.strs.is_empty() => Some(t.ints.get(i).copied().unwrap_or(t.default)),
                        _ => None,
                    });
                self.frames.last_mut().unwrap().slots[*slot] = Slot::Sel(v);
                if let Some(pc) = jump {
                    self.set_pc(pc);
                }
            }
            Instr::CaseTest(slot, conds, next) => {
                // the selector is taken out of its slot while the CASE
                // values are evaluated (no copy of a string selector)
                let sel = std::mem::replace(&mut self.frames.last_mut().unwrap().slots[*slot], Slot::None);
                let v = match &sel {
                    Slot::Sel(v) => v,
                    _ => &Value::Int(0),
                };
                let mut hit = Ok(false);
                for c in conds {
                    match self.case_match(v, c) {
                        Ok(false) => {}
                        r => {
                            hit = r;
                            break;
                        }
                    }
                }
                // (a CASE value that called a function may have left frames)
                if let Some(f) = self.frames.last_mut() {
                    if let Some(s) = f.slots.get_mut(*slot) {
                        *s = sel;
                    }
                }
                if !hit? {
                    self.set_pc(*next);
                }
            }
            Instr::Call(ci) => {
                let CallInstr { target, args, kind, try_, catch } = &**ci;
                let formed;
                let name: &str = match target {
                    CallTarget::Static(s) => s,
                    CallTarget::Form(_) => {
                        formed = self.resolve_target(target)?;
                        &formed
                    }
                };
                // one lookup: the function (the first one for event names).
                // An event function isn't one CALL can reach (Emuera's
                // GetNonEventLabel) unless イベント関数のCALLを許可する, and
                // then only its first definition runs, as in eramaker
                let callable = !is_event_name(name) || self.cfg.bool("イベント関数のCALLを許可する");
                let Some((f, single)) = self.prog.funcs.get(name).filter(|_| callable).map(|fs| (fs[0].clone(), fs.len() == 1 || is_event_name(name))) else {
                    if *try_ {
                        if let Some(c) = catch {
                            self.set_pc(*c);
                        }
                        return Ok(None);
                    }
                    return err(format!("function @{} not found", name));
                };
                let (vals, refs) = self.call_args(&f, args)?;
                self.pending_refs = refs;
                if single {
                    self.call_func(f, vals)?;
                } else {
                    self.call_name(name, vals)?;
                }
                if *kind == CallKind::Jump {
                    return Ok(Some(None));
                }
            }
            Instr::CallList(entries, kind) => {
                for (t, args) in entries {
                    let name = self.resolve_target(t)?;
                    // (event functions as for CALL)
                    let event = is_event_name(&name);
                    if self.has_func(&name) && (!event || self.cfg.bool("イベント関数のCALLを許可する")) {
                        let mut vals = Vec::new();
                        for a in args {
                            vals.push(Some(self.eval(a)?));
                        }
                        if event {
                            let f = self.prog.funcs.get(&name).expect("has_func")[0].clone();
                            self.call_func(f, vals)?;
                        } else {
                            self.call_name(&name, vals)?;
                        }
                        if *kind == CallKind::Jump {
                            return Ok(Some(None));
                        }
                        break;
                    }
                }
            }
            Instr::Goto(g) => {
                let (target, try_, catch) = (&g.0, &g.1, &g.2);
                let label = self.resolve_target(target)?;
                match body.labels.get(&label) {
                    Some(&t) => self.set_pc(t),
                    None => {
                        if *try_ {
                            // Emuera quirk: TRYCGOTO to a missing *constant* label
                            // (not a form) doesn't jump to catch - it just continues
                            // to the next instruction. The CATCH then skips to ENDCATCH.
                            // Only TRYCGOTOFORM (dynamic label) jumps to catch on missing label.
                            if matches!(target, CallTarget::Static(_)) {
                                // Constant label missing: don't jump, just continue
                            } else if let Some(c) = catch {
                                // Form label missing: jump to catch
                                self.set_pc(*c);
                            }
                        } else {
                            return err(format!("label ${} not found", label));
                        }
                    }
                }
            }
            Instr::GotoList(ts) => {
                for t in ts {
                    let label = self.resolve_target(t)?;
                    if let Some(&p) = body.labels.get(&label) {
                        self.set_pc(p);
                        break;
                    }
                }
            }
            Instr::Return(vals) => {
                let mut ri = 0;
                let mut si = 0;
                if vals.is_empty() {
                    self.set_result(0);
                }
                for e in vals {
                    match self.eval(e)? {
                        Value::Int(i) => {
                            self.set_global_i("RESULT", ri, i);
                            ri += 1;
                        }
                        Value::Str(s) => {
                            self.global_arr("RESULTS").set(si, Value::Str(s));
                            si += 1;
                        }
                    }
                }
                return Ok(Some(None));
            }
            Instr::ReturnF(v) => {
                // (Emuera-Anchor: a constant comes back as folded)
                self.tr_eval = self.tr_run && !folded_arg;
                let v = match v {
                    Some(e) => Some(self.eval(e)?),
                    None => None,
                };
                return Ok(Some(v));
            }
            Instr::End => {
                if !self.frames.iter().any(|fr| fr.func.is_function) {
                    self.set_result(0);
                }
                return Ok(Some(None));
            }
            Instr::Begin(s) => return Err(Ctrl::ScriptBegin(s.clone())),
            Instr::Restart => self.set_pc(0),
            Instr::Quit => return Err(Ctrl::Quit),
            Instr::Throw(fm) => {
                let s = self.eval_form(fm)?;
                return err(format!("THROW: {}", s));
            }
            Instr::Command(c) => {
                if self.tr_run && c.0 == "HTML_PRINT" {
                    self.tr_eval = true;
                }
                self.command(&c.0, &c.1)?
            }
        }
        Ok(None)
    }

    /// Does the SELECTCASE value match one CASE condition? Strings compare
    /// as text, everything else as integers.
    fn case_match(&mut self, v: &Value, c: &CaseCond) -> VmResult<bool> {
        Ok(match c {
            CaseCond::Eq(e) => {
                // literal CASEs compare in place
                match (v, e) {
                    (Value::Str(s), Expr::Str(lit)) => return Ok(s == lit),
                    (Value::Int(i), Expr::Int(n)) => return Ok(i == n),
                    _ => {}
                }
                let x = self.eval(e)?;
                match (v, &x) {
                    (Value::Int(a), Value::Int(b)) => a == b,
                    (Value::Str(a), Value::Str(b)) => a == b,
                    _ => v.as_string() == x.as_string(),
                }
            }
            CaseCond::Range(a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                if v.is_str() {
                    let s = v.as_string();
                    s >= a.as_string() && s <= b.as_string()
                } else {
                    let x = v.as_int();
                    x >= a.as_int() && x <= b.as_int()
                }
            }
            CaseCond::Is(op, e) => {
                let x = self.eval(e)?;
                if v.is_str() {
                    let (a, b) = (v.as_string(), x.as_string());
                    match op {
                        BinOp::Lt => a < b,
                        BinOp::Le => a <= b,
                        BinOp::Gt => a > b,
                        BinOp::Ge => a >= b,
                        BinOp::Eq => a == b,
                        _ => a != b,
                    }
                } else {
                    let (a, b) = (v.as_int(), x.as_int());
                    match op {
                        BinOp::Lt => a < b,
                        BinOp::Le => a <= b,
                        BinOp::Gt => a > b,
                        BinOp::Ge => a >= b,
                        BinOp::Eq => a == b,
                        BinOp::BitAnd => a & b != 0,
                        _ => a != b,
                    }
                }
            }
        })
    }

    /// `v op rhs`. Several values (`A = 1, 2, 3`) fill consecutive
    /// elements starting at `v`'s index; compound operators take one.
    fn assign(&mut self, v: &VarRef, op: AsgOp, rhs: &[Expr]) -> VmResult<()> {
        let p = self.locate(v)?;
        // Emuera-Anchor: a string assignment (any operator, also `'= a, b`)
        // reads with the translate flag and stores the translated text; a
        // constant one stores it as folded (ConstStr)
        if self.tr_run && self.tr_line & crate::translate::LINE_CONST == 0 && self.place_is_str(&p) {
            self.tr_eval = true;
        }
        if rhs.len() > 1 {
            if !matches!(op, AsgOp::Set | AsgOp::SetExpr) {
                return err("compound assignment cannot take multiple values");
            }
            // every value first, then the writes (Emuera's SET_Instruction):
            // a value may call a function that changes the same array, as
            // eraMegatenP's `RESULT_F = F(a), F(b)` does, and must not undo
            // the values written before it
            let vals = rhs.iter().map(|e| self.eval(e)).collect::<VmResult<Vec<Value>>>()?;
            for (k, val) in vals.into_iter().enumerate() {
                let q = Place { loc: p.loc.clone(), flat: p.flat + k };
                self.set_place(&q, val)?;
            }
            return Ok(());
        }
        // `X op= e` is Emuera's `X = X op e`, worked out left to right: X is
        // read before e runs, so a function in e that changes X doesn't
        // change what it is added to (eraMegatenP's `RESULT_F += GET_…()`,
        // whose call resets RESULT_F: a capacity of 20 came out as 1)
        let old = match op {
            AsgOp::Set | AsgOp::SetExpr => None,
            _ => {
                let old = self.get_place(&p);
                Some(if self.tr_eval { self.tr_read(&v.name, old, true) } else { old })
            }
        };
        let val = self.eval(&rhs[0])?;
        let new = match old {
            None => val,
            Some(old) => {
                if old.is_str() {
                    match op {
                        AsgOp::Add => Value::Str(old.into_string() + &val.into_string()),
                        AsgOp::Mul => Value::Str(old.into_string().repeat(val.as_int().max(0) as usize)),
                        _ => return err("invalid compound operator for string"),
                    }
                } else {
                    let (a, b) = (old.as_int(), val.as_int());
                    Value::Int(match op {
                        AsgOp::Add => a.wrapping_add(b),
                        AsgOp::Sub => a.wrapping_sub(b),
                        AsgOp::Mul => a.wrapping_mul(b),
                        AsgOp::Div => {
                            if b == 0 {
                                return err("division by zero");
                            }
                            a / b
                        }
                        AsgOp::Mod => {
                            if b == 0 {
                                return err("modulo by zero");
                            }
                            a % b
                        }
                        AsgOp::And => a & b,
                        AsgOp::Or => a | b,
                        AsgOp::Xor => a ^ b,
                        AsgOp::Shl => a.wrapping_shl(b as u32),
                        AsgOp::Shr => a.wrapping_shr(b as u32),
                        _ => unreachable!(),
                    })
                }
            }
        };
        self.store(v, &p, new)
    }

    /// Write an assignment result; read-only places go through `set_var`,
    /// which accepts the writable pseudo variables (WINDOW_TITLE, …).
    fn store(&mut self, v: &VarRef, p: &Place, val: Value) -> VmResult<()> {
        if matches!(p.loc, Loc::Ro(_)) {
            return self.set_var(v, val);
        }
        self.set_place(p, val)
    }

    // ---------------------------------------------------------------- output
    /// Output text for a PRINT-family command: colours (D ignores
    /// SETCOLOR), PRINTC column padding, then newline / WAIT per the flags.
    pub fn do_print(&mut self, s: &str, fl: PrintFlags) -> VmResult<()> {
        // PRINTD and the other …D prints ignore SETCOLOR only: the font
        // style (FONTBOLD, FONTITALIC, FONTSTYLE) stays (Emuera's
        // EmueraConsole.Style keeps userStyle.FontStyle and Fontname)
        let saved = if fl.default_color { Some(self.con.style.clone()) } else { None };
        if fl.default_color {
            self.con.style.fg = self.con.default_fg;
        }
        // Emuera pads right-aligned items to PRINTCLENGTH and left-aligned
        // ones (PRINTLC) to one more
        let text = match fl.column {
            Some(Align::Left) => pad(s, self.con.printc_len + 1, Align::Left),
            Some(a) => pad(s, self.con.printc_len, a),
            None => s.to_string(),
        };
        if fl.single {
            // PRINTSINGLE: truncate to the console width, no wrapping
            let mut w = 0;
            let t: String = text
                .chars()
                .take_while(|c| {
                    w += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(1);
                    w <= self.con.width
                })
                .collect();
            self.con.print_ex(&t, !fl.plain);
            self.con.newline();
        } else {
            match fl.column {
                Some(_) if !fl.plain && !text.contains('\n') => self.con.print_unit(&text),
                _ => self.con.print_ex(&text, !fl.plain),
            }
            if fl.newline {
                self.con.newline();
            }
        }
        if let Some(st) = saved {
            self.con.style = st;
        }
        if fl.wait {
            self.wait()?;
        }
        Ok(())
    }

    // ----------------------------------------------------------------- input
    /// Ask the frontend for input; None means a timeout. Quitting the
    /// frontend becomes `Ctrl::Quit`.
    pub fn raw_input(&mut self, req: &InputReq) -> VmResult<Option<String>> {
        self.note_running();
        self.con.waits = self.con.waits.wrapping_add(1);
        // eraMidi: a song named in a line printed since the last input
        // starts as it shows, unless it is the one playing already
        if let Some(n) = self.con.note_line.take().and_then(|l| crate::sound::eramidi_song(&l)) {
            if let (Some(s), Some(f)) = (self.sound.as_mut(), crate::sound::eramidi_file(&self.game_dir, &n)) {
                if s.bgm_file() != Some(f.as_path()) {
                    s.play_bgm(&f);
                }
            }
        }
        let r = self.raw_input_in(req);
        // (the settings page may have turned sound off or on meanwhile)
        if let Some(s) = self.sound.as_mut() {
            s.set_on(self.con.sound_on);
        }
        r
    }

    fn raw_input_in(&mut self, req: &InputReq) -> VmResult<Option<String>> {
        // During a ctrl-z rewind, feed replayed inputs instead of prompting.
        // next_replay clears the replaying flag when the queue is exhausted,
        // so normal prompting resumes then.
        if self.ctrl_z.replaying {
            match self.ctrl_z.next_replay() {
                Some(s) => {
                    // Simulated player: type the replayed input into the input
                    // bar, then simulate Enter so the input goes through the
                    // normal frontend path (mes_skip, skip_disp, begin_input,
                    // … all apply as for a real player). The <setting>ms delay
                    // between inputs comes after fe.input returns below.
                    let mut delay_ms = Self::ctrl_z_replay_delay_ms();
                    // Don't let the inter-input delay outrun a timed wait's
                    // timeout: cap it to 100ms before the timeout so the
                    // replay keeps pace with real play (TWAIT, TINPUT,
                    // TINPUTS). No timeout: use the configured delay as-is.
                    if let Some(t) = req.timeout_ms {
                        delay_ms = delay_ms.min(t.saturating_sub(100));
                    }
                    let remaining = self.ctrl_z.replay.len() + 1;
                    self.fe.ctrl_z_replay(remaining, delay_ms);
                    // EMUERA_CREATE_UNDO_LOG: record each replayed input.
                    // Use the replayed value itself (empty for waits) rather
                    // than req.kind, because req.kind may be Wait even for a
                    // non-empty replayed value (e.g. after CtrlZRevert reuses
                    // the original req). Matches the history export format.
                    if let Some(path) = &self.undo_log_path {
                        let entry = if s.is_empty() { "<enter>".to_string() } else { s.clone() };
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                            let _ = f.write_all(entry.as_bytes());
                            let _ = f.write_all(b"\n");
                        }
                    }
                    self.ctrl_z.pending_input = Some(s.clone());
                    self.fe.set_ctrl_z_inputs(&self.ctrl_z.inputs, Some(&s));
                    let r = self.fe.input(&mut self.con, &mut self.res, req);
                    let result = match r {
                        InputResult::Text { value, label } => {
                            self.player_log(&value);
                            self.last_input = value.clone();
                            let label = if value.is_empty() { &self.con.last_print } else { &label };
                            self.ctrl_z.record(&value, label);
                            Ok(Some(value))
                        }
                        InputResult::Line(s) => {
                            self.player_log(&s);
                            self.macro_queue = crate::macros::expand(&s).into();
                            let p = self.macro_queue.pop_front().unwrap_or_default();
                            match self.macro_piece(p, req) {
                                InputResult::Text { value, label } => {
                                    self.last_input = value.clone();
                                    let label = if value.is_empty() { &self.con.last_print } else { &label };
                                    self.ctrl_z.record(&value, label);
                                    Ok(Some(value))
                                }
                                InputResult::Skip(s) => {
                                    self.mes_skip = true;
                                    self.last_input = s.clone();
                                    self.ctrl_z.record(&s, &s);
                                    Ok(Some(s))
                                }
                                _ => Ok(None),
                            }
                        }
                        InputResult::Skip(s) => {
                            self.player_log(&s);
                            self.mes_skip = true;
                            self.last_input = s.clone();
                            self.ctrl_z.record(&s, &s);
                            Ok(Some(s))
                        }
                        InputResult::Timeout => Ok(None),
                        InputResult::Quit => Err(Ctrl::Quit),
                        InputResult::Hotkey(h) => {
                            self.hotkey(h)?;
                            return self.raw_input(req);
                        }
                        InputResult::Debug(a) => {
                            self.debug_action(a);
                            return self.raw_input(req);
                        }
                        InputResult::CtrlZRevert { inputs_to_drop, backup_saves, keep_saves } => {
                            self.ctrl_z_revert(inputs_to_drop, backup_saves, keep_saves)?;
                            return self.raw_input(req);
                        }
                    };
                    if delay_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        // redraw so the top bar shows replay progress during the pause
                        self.fe.refresh(&mut self.con, &mut self.res);
                    }
                    return result;
                }
                // replay exhausted: clear the top bar progress text
                None => self.fe.ctrl_z_replay(0, 0),
            }
        }
        // SKIPDISP skips the WAIT family along with the prints (Emuera's
        // IS_PRINT flag), and a script INPUT under it is an error
        if self.con.skip_disp {
            if req.kind == InputKind::Wait {
                self.player_log("<enter>");
                self.ctrl_z.record("", &self.con.last_print);
                return Ok(Some(String::new()));
            }
            if !self.con.skip_user {
                // the engine's own skipping: the input is passed over
                return Ok(None);
            }
            if !self.frames.is_empty() {
                self.con.skip_disp = false;
                return err("input was requested while SKIPDISP is on");
            }
        }
        // message skip (a right click, SKIPLOG 1): the WAIT family passes
        // by itself until an input needs a value or a FORCEWAIT, as in Emuera
        if self.mes_skip {
            if req.kind == InputKind::Wait && !req.stop_skip {
                self.player_log("<enter>");
                self.ctrl_z.record("", &self.con.last_print);
                return Ok(Some(String::new()));
            }
            self.mes_skip = false;
        }
        // debugging aid (see main.rs): run @__INJECT at input number N
        self.inputs_seen += 1;
        if let Some(n) = self.inject_at {
            if self.inputs_seen == n {
                self.inject_at = None;
                self.call_name("__INJECT", Vec::new())?;
            }
        }
        // keep the unpacked graphics buffers and compiled bodies within
        // their memory budgets
        self.res.trim_graphics();
        self.trim_code();
        // EMUERA_MEMSTATS=<file>: what the memory holds, at every input
        if let Some(f) = &self.memstats {
            let _ = std::fs::write(f, self.mem_report());
        }
        let _wait = prof::Waiting::new();
        if prof::ON.load(std::sync::atomic::Ordering::Relaxed) {
            let st: Vec<String> =
                self.frames.iter().map(|f| format!("{}:{}", f.func.name, f.body.lines.get(f.pc.saturating_sub(1)).map_or(0, |l| l.1))).collect();
            prof::set_waiting_at(format!("{:?} at {}", req.kind, st.join(" > ")));
        }
        self.con.width = self.fe.cols().saturating_sub(1).max(20);
        // Emuera flushes an unfinished line when the script stops for input
        // (RunEmueraProgram → PrintFlush), so later output starts afresh.
        if !self.con.cur.is_empty() {
            self.con.newline();
        }
        if req.kind != InputKind::Wait {
            let site = self.frames.last().map_or((0, 0), |f| (Rc::as_ptr(&f.func) as usize, f.pc));
            self.con.begin_input(site, req.kind == InputKind::Int);
        }
        // a typed line answers this input and the following ones, as
        // Emuera's PressEnterKey loop does, until Esc stops it
        if !self.macro_queue.is_empty() && self.fe.macro_stop() {
            self.macro_queue.clear();
        }
        let r = match self.macro_queue.pop_front() {
            Some(p) => {
                self.flush();
                self.macro_piece(p, req)
            }
            None => {
                // expose the recorded inputs so the Tty settings overlay can show
                // the history list, with an optional value to pre-fill in the
                // input box when reverting to an earlier input point. After the
                // replay finishes, the target input (a wait included) is
                // presented here with its prefill, so the player confirms it.
                let prefill = self.ctrl_z.pending_input.take();
                self.fe.set_ctrl_z_inputs(&self.ctrl_z.inputs, prefill.as_deref());
                self.fe.input(&mut self.con, &mut self.res, req)
            }
        };
        // Reset infinite loop timer on any input (including timeout/quit)
        self.loop_check_time = std::time::Instant::now();
        let r = match r {
            // Emuera's system and debug commands: a typed line of more than
            // the `@`, not for a one-key input (doSystemCommand); the input
            // is asked for again
            InputResult::Line(s) if !req.one && s.chars().count() > 1 && s.starts_with('@') => {
                self.system_command(&s)?;
                return self.raw_input(req);
            }
            InputResult::Line(s) => {
                self.macro_queue = crate::macros::expand(&s).into();
                let p = self.macro_queue.pop_front().unwrap_or_default();
                self.macro_piece(p, req)
            }
            r => r,
        };
        match r {
            InputResult::Line(s) => {
                self.player_log(&s);
                self.last_input = s.clone();
                self.ctrl_z.record(&s, &s);
                Ok(Some(s))
            }
            InputResult::Text { value, label } => {
                self.player_log(&value);
                self.last_input = value.clone();
                // a WAIT has an empty value: show the last printed line as
                // its history label so `[WAIT] <last PRINT>` appears even
                // when it wasn't skipped
                let label = if value.is_empty() { &self.con.last_print } else { &label };
                self.ctrl_z.record(&value, label);
                Ok(Some(value))
            }
            InputResult::Skip(s) => {
                self.mes_skip = true;
                self.last_input = s.clone();
                self.ctrl_z.record(&s, &s);
                Ok(Some(s))
            }
            InputResult::Timeout => {
                // a timed wait/input that reached its timeout: record an empty
                // entry so a CTRL-Z replay consumes a slot for it and stays in
                // sync with real play (TWAIT, TINPUT, TINPUTS all time out here)
                self.player_log("<timeout>");
                self.ctrl_z.record("", &self.con.last_print);
                Ok(None)
            }
            InputResult::Quit => Err(Ctrl::Quit),
            InputResult::Hotkey(h) => {
                self.hotkey(h)?;
                self.raw_input(req)
            }
            InputResult::Debug(a) => {
                self.debug_action(a);
                self.raw_input(req)
            }
            InputResult::CtrlZRevert { inputs_to_drop, backup_saves, keep_saves } => {
                self.ctrl_z_revert(inputs_to_drop, backup_saves, keep_saves)?;
                self.raw_input(req)
            }
        }
    }

    /// One input of a typed line: `\e` starts message skipping after it,
    /// and a one-key input takes its first character (whatever the config
    /// says about long ones, which is for clicks).
    fn macro_piece(&self, (s, skip): (String, bool), req: &InputReq) -> InputResult {
        let s = if req.one { s.chars().take(1).collect() } else { s };
        if skip {
            InputResult::Skip(s)
        } else {
            InputResult::Text { value: s.clone(), label: s }
        }
    }

    /// WAIT: show everything, continue on any key / click.
    pub fn wait(&mut self) -> VmResult<()> {
        self.wait_ex(false)
    }

    /// WAIT, or FORCEWAIT (`force`: message skipping stops here).
    pub fn wait_ex(&mut self, force: bool) -> VmResult<()> {
        self.comend_wait = false;
        if !self.con.cur.is_empty() {
            self.con.newline();
        }
        self.raw_input(&InputReq { kind: InputKind::Wait, one: true, timeout_ms: None, stop_skip: force })?;
        Ok(())
    }

    /// INPUT-style integer input: re-asks on non-numbers, empty input gives
    /// the default; full-width digits are accepted. Callers store RESULT.
    pub fn input_int(&mut self, default: Option<i64>, timeout: Option<u64>, one: bool) -> VmResult<i64> {
        loop {
            let r = self.raw_input(&InputReq { kind: InputKind::Int, one, timeout_ms: timeout, stop_skip: false })?;
            self.is_timeout = r.is_none();
            let s = match r {
                None => return Ok(default.unwrap_or(0)),
                Some(s) => s,
            };
            let s = self.one_char(s, one);
            let t = s.trim();
            if t.is_empty() {
                if let Some(d) = default {
                    return Ok(d);
                }
                continue;
            }
            if let Ok(v) = t.parse::<i64>() {
                return Ok(v);
            }
            // full-width digits
            let half: String =
                t.chars().map(|c| if ('０'..='９').contains(&c) { char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap() } else { c }).collect();
            if let Ok(v) = half.parse::<i64>() {
                return Ok(v);
            }
        }
    }

    /// INPUTS-style string input; empty input gives the default. Callers
    /// store RESULTS.
    pub fn input_str(&mut self, default: Option<String>, timeout: Option<u64>, one: bool) -> VmResult<String> {
        let r = self.raw_input(&InputReq { kind: InputKind::Str, one, timeout_ms: timeout, stop_skip: false })?;
        self.is_timeout = r.is_none();
        Ok(match r.map(|s| self.one_char(s, one)) {
            None => default.unwrap_or_default(),
            Some(s) if s.is_empty() => default.unwrap_or_default(),
            Some(s) => s,
        })
    }

    /// A one-key input (ONEINPUT…) keeps the answer's first character, as
    /// Emuera does unless the config allows longer ones.
    fn one_char(&self, s: String, one: bool) -> String {
        if one && !self.cfg.bool("ONEINPUT系命令でマウスによる2文字以上の入力を許可する") {
            s.chars().next().map(String::from).unwrap_or_default()
        } else {
            s
        }
    }

    /// Every few thousand instructions: while a script computes for a long
    /// time, keep the screen up to date (as Emuera does) and let Ctrl+C
    /// quit, so a long or endless loop never looks like a dead program.
    fn tick(&mut self) -> VmResult<()> {
        if self.last_draw.elapsed() < std::time::Duration::from_millis(150) {
            return Ok(());
        }
        self.last_draw = std::time::Instant::now();
        if self.fe.poll_interrupt() {
            return Err(Ctrl::Quit);
        }
        if self.con.dirty && self.con.redraw && self.fe.live_updates() {
            self.flush();
        }
        self.note_running();
        self.fe.busy(&self.con);

        // Infinite loop detection (Emuera's "InfiniteLoopAlertTime" config):
        // a script running this long since the last input asks the player
        // whether to stop it (Process.checkInfiniteLoop)
        let alert_ms = self.con.infinite_loop_alert_time;
        if alert_ms > 0 && !self.con.disable_infinite_loop_detection && !self.ctrl_z.replaying {
            let elapsed = self.loop_check_time.elapsed().as_millis() as u64;
            if elapsed >= alert_ms {
                let (file, line, func) = match self.frames.last() {
                    Some(f) => {
                        let (file, line) = f.body.lines.get(f.pc.saturating_sub(1)).copied().unwrap_or((f.func.file, f.func.line));
                        (self.prog.files.get(file as usize).cloned().unwrap_or_default(), line, f.func.name.to_string())
                    }
                    None => (String::new(), 0, String::new()),
                };
                let msg = t!(
                    "Now running line {line} of {file} (@{func}).\n{ms} ms have passed since the last input.\nStop the script? (unsaved progress is lost)",
                    line = line,
                    file = file,
                    func = func,
                    ms = elapsed
                );
                if self.fe.confirm(&mut self.con, &mut self.res, &msg) {
                    let msg2 = t!("Are you sure? You may also wait for the line to finish (lines may occasionally freeze up).");
                    if self.fe.confirm2(&mut self.con, &mut self.res, &msg2) {
                        // as Emuera: an error at this line, which ends the
                        // script (SelectExitInfiniteLoopMB)
                        return Err(Ctrl::Error(t!("stopped by the player: a possible infinite loop"), false));
                    }
                }
                // going on: count again from now
                self.loop_check_time = std::time::Instant::now();
            }
        }

        Ok(())
    }

    /// Put the innermost function's name in `con.running`.
    fn note_running(&mut self) {
        if let Some(f) = self.frames.last() {
            if *self.con.running != *f.func.name {
                self.con.running.clear();
                self.con.running.push_str(&f.func.name);
                crate::sys::set_last_function(&f.func.name);
            }
        }
    }

    /// Push pending output to the frontend without waiting.
    pub fn flush(&mut self) {
        self.con.width = self.fe.cols().saturating_sub(1).max(20);
        self.fe.flush(&mut self.con, &mut self.res);
    }
}

/// Is a FOR loop at `v` still running? (counts down for negative steps)
fn for_cond(v: i64, end: i64, step: i64) -> bool {
    if step >= 0 {
        v < end
    } else {
        v > end
    }
}

/// Variables computed on read (CHARANUM, RAND, GAMEBASE_*, *NAME…) that
/// have no storage of their own.
pub fn pseudo_var(name: &str) -> bool {
    matches!(
        name,
        "RAND"
            | "CHARANUM"
            | "LINECOUNT"
            | "ISTIMEOUT"
            | "__INT_MAX__"
            | "__INT_MIN__"
            | "WINDOW_TITLE"
            | "DRAWLINESTR"
            | "MONEYLABEL"
            | "SAVEDATA_TEXT"
            | "LASTLOAD_TEXT"
            | "LASTLOAD_NO"
            | "LASTLOAD_VERSION"
            | "GAMEBASE_CODE"
            | "GAMEBASE_GAMECODE"
            | "GAMEBASE_VERSION"
            | "GAMEBASE_ALLOWVERSION"
            | "GAMEBASE_DEFAULTCHARA"
            | "GAMEBASE_NOITEM"
            | "GAMEBASE_AUTHOR"
            | "GAMEBASE_AUTHER"
            | "GAMEBASE_YEAR"
            | "GAMEBASE_TITLE"
            | "GAMEBASE_INFO"
            | "CDFLAGNAME1"
            | "CDFLAGNAME2"
    ) || (name.ends_with("NAME") && table_for_var(name).is_some() && name != "NAME")
}

/// Pad to `w` half-width columns (Shift_JIS byte width). Right-align by default.
pub fn pad(s: &str, w: usize, a: Align) -> String {
    let len = sjis_len(s);
    if len >= w {
        return s.to_string();
    }
    let sp = " ".repeat(w - len);
    match a {
        Align::Left => format!("{}{}", s, sp),
        _ => format!("{}{}", sp, s),
    }
}

/// Emuera-Anchor: the table a variable's value translates through: a CSV
/// name array's own, and Str_TR for STR, TSTR, SAVESTR, RESULTS and
/// GLOBALS (Anchor's Str1DVariableToken does it for all five).
fn tr_table(name: &str) -> Option<&'static str> {
    match name {
        "STR" | "TSTR" | "SAVESTR" | "RESULTS" | "GLOBALS" => Some("STRNAME"),
        "CDFLAGNAME1" => Some("CDFLAG1"),
        "CDFLAGNAME2" => Some("CDFLAG2"),
        n if n.ends_with("NAME") => table_for_var(n),
        _ => None,
    }
}

/// Seconds since the first trace line (EMUERA_TRACE timing).
fn trace_clock() -> f64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

/// Which CSV name table indexes a variable.
#[derive(Clone, Copy, Debug)]
pub enum Tbl {
    None,
    Static(&'static str),
    /// the variable's own name (a table named like an ERH variable)
    Own,
}

/// What a variable name means whatever function uses it (cached in the
/// `VarRef`, packed in a u64; `Vm::var_info` adds the function's own #DIMs).
#[derive(Clone, Copy)]
pub struct NameInfo {
    /// [`name_hash`] of the name
    hash: u32,
    table: Tbl,
    /// LOCAL 1, LOCALS 2, ARG 3, ARGS 4, else 0
    local_family: u8,
    user: Option<(bool, usize)>,
    csv_name: bool,
    pseudo: bool,
    system: Option<&'static VarDef>,
}

/// A variable name's 31-bit hash, kept with what the name means
/// ([`NameInfo`]) and for each function's `#DIM`s ([`Body::dim_hashes`]).
fn name_hash(name: &str) -> u32 {
    vars::str_hash(name) & 0x7FFF_FFFF
}

/// What a variable name means inside a function (see `Vm::var_info`).
#[derive(Clone, Copy)]
pub struct VarInfo {
    table: Tbl,
    private: bool,
    is_static: bool,
    /// index in the function's `static_cache`
    skey: u32,
    /// user `#DIM`: (CHARADATA, dimensions)
    user: Option<(bool, usize)>,
    csv_name: bool,
    pseudo: bool,
    system: Option<&'static VarDef>,
}

impl NameInfo {
    /// bits 0-5 table (0 none, 1.. TABLE_NAMES + 1, 63 own), 6-8 LOCAL
    /// family, 9 user #DIM, 10 CHARADATA, 11-12 its dimensions, 13 CSV
    /// name array, 14 pseudo, 16-31 system variable + 1, 32-62 the name's
    /// hash, 63 set
    fn pack(&self) -> u64 {
        let t: u64 = match self.table {
            Tbl::None => 0,
            Tbl::Own => 63,
            Tbl::Static(t) => crate::csvdata::TABLE_NAMES.iter().position(|x| *x == t).map_or(0, |i| i as u64 + 1),
        };
        let mut p = t | (self.local_family as u64) << 6;
        if let Some((chara, dims)) = self.user {
            p |= 1 << 9 | (chara as u64) << 10 | (dims.min(3) as u64) << 11;
        }
        p |= (self.csv_name as u64) << 13 | (self.pseudo as u64) << 14;
        if let Some(d) = self.system {
            let i = (d as *const VarDef as usize - SYSTEM_VARS.as_ptr() as usize) / size_of::<VarDef>();
            p |= (i as u64 + 1) << 16;
        }
        p | (self.hash as u64) << 32 | 1 << 63
    }

    fn unpack(p: u64) -> NameInfo {
        let table = match p & 63 {
            0 => Tbl::None,
            63 => Tbl::Own,
            i => Tbl::Static(crate::csvdata::TABLE_NAMES[i as usize - 1]),
        };
        let sys = (p >> 16) & 0xFFFF;
        NameInfo {
            hash: (p >> 32) as u32 & 0x7FFF_FFFF,
            table,
            local_family: ((p >> 6) & 7) as u8,
            user: (p & 1 << 9 != 0).then_some((p & 1 << 10 != 0, ((p >> 11) & 3) as usize)),
            csv_name: p & 1 << 13 != 0,
            pseudo: p & 1 << 14 != 0,
            system: (sys != 0).then(|| &SYSTEM_VARS[sys as usize - 1]),
        }
    }
}

impl std::fmt::Debug for NameInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("NameInfo")
    }
}

impl std::fmt::Debug for VarInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("VarInfo")
    }
}

/// `EMUERA_PROFILE=<file>`: which ERB functions the time goes to. A thread
/// samples the running function every millisecond and rewrites `<file>`
/// with the counts every two seconds (so it survives the game being
/// killed). Off, it costs one relaxed load per call.
pub mod prof {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    pub static ON: AtomicBool = AtomicBool::new(false);
    /// the running function, as the address of its `Function`
    pub static CUR: AtomicUsize = AtomicUsize::new(0);
    static NAMES: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);

    /// waiting for the player: not counted
    pub static WAIT: AtomicBool = AtomicBool::new(false);
    /// the call stack of the last input wait
    static WAIT_AT: Mutex<String> = Mutex::new(String::new());

    pub fn set_waiting_at(s: String) {
        *WAIT_AT.lock().unwrap() = s;
    }

    /// Marks the time until it is dropped as waiting for input.
    pub struct Waiting;
    impl Waiting {
        pub fn new() -> Waiting {
            WAIT.store(true, Ordering::Relaxed);
            Waiting
        }
    }
    impl Drop for Waiting {
        fn drop(&mut self) {
            WAIT.store(false, Ordering::Relaxed);
        }
    }

    pub fn enter(f: &std::sync::Arc<crate::ast::Function>) {
        let id = std::sync::Arc::as_ptr(f) as usize;
        if CUR.swap(id, Ordering::Relaxed) != id {
            let mut n = NAMES.lock().unwrap();
            n.get_or_insert_with(HashMap::new).entry(id).or_insert_with(|| f.name.to_string());
        }
    }

    pub fn start(path: String) {
        ON.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            let mut counts: HashMap<usize, u64> = HashMap::new();
            let mut total = 0u64;
            let mut last = std::time::Instant::now();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(1));
                let c = CUR.load(Ordering::Relaxed);
                if c != 0 && !WAIT.load(Ordering::Relaxed) {
                    *counts.entry(c).or_default() += 1;
                    total += 1;
                }
                if last.elapsed().as_secs() >= 2 {
                    last = std::time::Instant::now();
                    let names = NAMES.lock().unwrap().clone().unwrap_or_default();
                    let mut v: Vec<(&usize, &u64)> = counts.iter().collect();
                    v.sort_by(|a, b| b.1.cmp(a.1));
                    let mut out = format!("{} input: {}\n", if WAIT.load(Ordering::Relaxed) { "waiting for" } else { "last" }, WAIT_AT.lock().unwrap());
                    out += &format!("{} samples (1 ms each), time spent in each function itself:\n", total);
                    for (id, n) in v.into_iter().take(60) {
                        out += &format!("{:6.1}% {:8} {}\n", *n as f64 * 100.0 / total.max(1) as f64, n, names.get(id).map(String::as_str).unwrap_or("?"));
                    }
                    let _ = std::fs::write(&path, out);
                }
            }
        });
    }
}

/// Emuera's event functions (IdentifierDictionary.IsEventLabelName): every
/// definition of one runs, by #ONLY / #PRI / #LATER / #SINGLE.
pub fn is_event_name(name: &str) -> bool {
    matches!(name, "EVENTFIRST" | "EVENTTRAIN" | "EVENTSHOP" | "EVENTBUY" | "EVENTCOM" | "EVENTTURNEND" | "EVENTCOMEND" | "EVENTEND" | "EVENTLOAD")
}

#[cfg(test)]
mod nameinfo_tests {
    use super::*;

    #[test]
    fn pack_roundtrip() {
        for t in crate::csvdata::TABLE_NAMES {
            for (local, user) in [(0u8, None), (3, Some((true, 2))), (4, Some((false, 3)))] {
                let n = NameInfo {
                    hash: 0x1234_5678,
                    table: Tbl::Static(t),
                    local_family: local,
                    user,
                    csv_name: true,
                    pseudo: false,
                    system: system_var("CFLAG"),
                };
                let u = NameInfo::unpack(n.pack());
                assert!(matches!(u.table, Tbl::Static(x) if x == *t));
                assert_eq!((u.hash, u.local_family, u.user, u.csv_name, u.pseudo), (0x1234_5678, local, user, true, false));
                assert!(std::ptr::eq(u.system.unwrap(), system_var("CFLAG").unwrap()));
            }
        }
        // every name table_for_var can give is in TABLE_NAMES
        for v in ["ABL", "PALAMNAME", "ITEMPRICE", "TRAINNAME", "STR", "GLOBALSNAME", "TIMENAME", "CDOWN"] {
            assert!(crate::csvdata::TABLE_NAMES.contains(&table_for_var(v).unwrap()), "{}", v);
        }
        for d in SYSTEM_VARS {
            let n = NameInfo { hash: 0x7FFF_FFFF, table: Tbl::Own, local_family: 0, user: None, csv_name: false, pseudo: true, system: Some(d) };
            let u = NameInfo::unpack(n.pack());
            assert!(std::ptr::eq(u.system.unwrap(), d) && matches!(u.table, Tbl::Own) && u.pseudo && u.hash == 0x7FFF_FFFF);
        }
    }
}
