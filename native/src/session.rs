//! session <machine.bin>: Linux machines for a program to use. native/session.ts is the client.
//! Boots the machine to its shell, then takes requests on stdin and answers each one on stdout, in any order:
//!   <tag> exec <machine> <max steps> <bytes>\n<command>   run a shell command
//!   <tag> snapshot <machine>                              value = the snapshot
//!   <tag> fork <snapshot>                                 value = a new machine in exactly that state
//!   <tag> hash <machine>                                  value = hash of registers, console rings and RAM
//!   <tag> close <machine>   |   <tag> drop <snapshot>
//! Answer: <tag> <status> <value> <steps> <bytes>\n<output or error text>. Status: ok (exec: value = exit code), timeout,
//! stuck (everything sleeps for good), halted, error. Machine 0 is there from the start; answer 0 says it is ready.
//! Every exec has its own thread. A run is a function of the snapshot and the commands since, whatever else runs.
use crate::{drain, fnv, machine::*, machines, push_rx, ram_hash, to_prompt, PW};
use std::{collections::HashMap, io::{BufRead, Read, Write}, sync::{Arc, Mutex}, thread::Scope};

/// Steps between two looks at the console. Small, because a guest that has answered sleeps, and sleep makes its clock jump.
const CHUNK: u32 = 20_000;
/// Runs in the guest on its console: reads "id length" and a command, runs it, prints RS id exit-code RS. Commands share
/// one shell, so cd and variables stay. If a command ends that shell (exit, a syntax error), the outer loop says so and starts another.
const SERVER: &str = r#"stty raw -echo; export LS_COLORS=none TERM=dumb; printf "\036x 0\036"; while :; do sh -c 'while read -r id n; do eval "$(head -c $n)" </dev/null; printf "\036$id $?\036"; done'; printf "\036x $?\036"; done"#;
const RS: u8 = 0x1e;

type Page = Arc<[u32]>;
struct Slot { m: Machine, pages: Vec<Page>, execs: u32, lost: bool }  // pages: RAM at the last snapshot or fork; m.dirty: changed since
struct Snap { s: [u32; WORDS], io: Vec<u32>, pages: Vec<Page>, execs: u32 }
struct Answer { status: &'static str, value: u32, steps: u64, text: Vec<u8> }
fn ok(value: u32) -> Answer { Answer { status: "ok", value, steps: 0, text: vec![] } }
fn error(text: &str) -> Answer { Answer { status: "error", value: 0, steps: 0, text: text.into() } }

/// Finds the end mark of command `id` (or of the shell itself) in `out`: where it starts, and the exit code.
fn end_mark(out: &[u8], from: usize, id: u32) -> Option<(usize, u32)> {
    let at: Vec<usize> = (from..out.len()).filter(|&i| out[i] == RS).collect();
    at.windows(2).find_map(|w| {
        let (who, code) = std::str::from_utf8(&out[w[0] + 1..w[1]]).ok()?.split_once(' ')?;
        if who == "x" || who == id.to_string() { Some((w[0], code.parse().ok()?)) } else { None }
    })
}

impl Slot {
    fn new(m: Machine) -> Self { let pages = m.ram.chunks(PW).map(Arc::from).collect(); Slot { m, pages, execs: 0, lost: false } }

    /// Types `input` and runs until the end mark of command `self.execs`.
    fn talk(&mut self, input: &[u8], limit: u64) -> Answer {
        let (mut sent, mut out, mut steps) = (0, vec![], 0u64);
        let status = loop {
            sent += push_rx(&mut self.m, &input[sent..]);
            let (n, had) = (self.m.run(CHUNK), out.len());
            steps += n as u64;
            drain(&mut self.m, &mut out);
            if let Some((at, value)) = end_mark(&out, had.saturating_sub(32), self.execs) { out.truncate(at); return Answer { status: "ok", value, steps, text: out }; }
            if self.m.s[HALT] != 0 { break "halted"; }
            if n == 0 && out.len() == had && sent == input.len() { break "stuck"; }
            if steps >= limit { break "timeout"; }
        };
        self.lost = true;  // the command still has the console
        Answer { status, value: 0, steps, text: out }
    }
    fn exec(&mut self, command: &[u8], limit: u64) -> Answer {
        if self.lost { return error("the last command did not end; fork a snapshot"); }
        self.execs += 1;
        self.talk(&[format!("{} {}\n", self.execs, command.len()).as_bytes(), command].concat(), limit)
    }
    /// Copies only the pages that changed since the last snapshot or fork.
    fn save(&mut self) -> Snap {
        for (p, page) in self.pages.iter_mut().enumerate() { if self.m.dirty[p] { *page = Arc::from(&self.m.ram[p * PW..(p + 1) * PW]); } }
        self.clean();
        Snap { s: self.m.s, io: self.m.io.clone(), pages: self.pages.clone(), execs: self.execs }
    }
    /// Becomes the machine of the snapshot. Copies only the pages that differ from it.
    fn load(&mut self, from: &Snap) {
        for (p, page) in from.pages.iter().enumerate() {
            if self.m.dirty[p] || !Arc::ptr_eq(page, &self.pages[p]) { self.m.ram[p * PW..(p + 1) * PW].copy_from_slice(page); }
        }
        self.pages.clone_from(&from.pages);
        self.m.s = from.s; self.m.io.clone_from(&from.io); self.execs = from.execs; self.lost = false;
        self.clean();
    }
    fn clean(&mut self) { self.m.dirty.fill(false); self.m.flush(); }
}

/// `machines`: None while an exec has it. `spare`: closed machines, reused by fork because their RAM is mostly right already.
#[derive(Default)]
struct Pool { machines: HashMap<u32, Option<Slot>>, snaps: HashMap<u32, Snap>, spare: Vec<Slot>, next: u32 }
impl Pool {
    fn id(&mut self) -> u32 { self.next += 1; self.next }
    fn idle(&mut self, id: u32) -> Result<&mut Option<Slot>, &'static str> {
        match self.machines.get_mut(&id) { None => Err("no such machine"), Some(None) => Err("the machine is busy"), Some(slot) => Ok(slot) }
    }
}

fn answer(tag: &str, a: Answer) {
    let mut o = std::io::stdout().lock();
    write!(o, "{tag} {} {} {} {}\n", a.status, a.value, a.steps, a.text.len()).and_then(|_| o.write_all(&a.text)).and_then(|_| o.flush()).expect("the client is gone");
}

fn request<'s>(line: &str, input: &mut impl Read, pool: &'s Mutex<Pool>, scope: &'s Scope<'s, '_>) -> Result<Option<Answer>, &'static str> {
    let w: Vec<&str> = line.split(' ').collect();
    let num = |i: usize| w.get(i).and_then(|x| x.parse::<u64>().ok()).ok_or("bad request");
    let id = num(2)? as u32;
    let mut p = pool.lock().unwrap();
    Ok(Some(match w[1] {
        "exec" => {
            let (limit, mut command) = (num(3)?, vec![0; num(4)? as usize]);
            input.read_exact(&mut command).map_err(|_| "the command is cut off")?;
            let mut slot = p.idle(id)?.take().unwrap();
            let tag = w[0].to_string();
            scope.spawn(move || { let a = slot.exec(&command, limit); pool.lock().unwrap().machines.insert(id, Some(slot)); answer(&tag, a); });
            return Ok(None);
        }
        "snapshot" => {
            let slot = p.idle(id)?.as_mut().unwrap();
            if slot.lost { return Err("the last command did not end"); }
            let (snap, n) = (slot.save(), p.id());
            p.snaps.insert(n, snap);
            ok(n)
        }
        "fork" => {
            let spare = p.spare.pop();
            let snap = p.snaps.get(&id).ok_or("no such snapshot")?;
            let slot = match spare {
                Some(mut slot) => { slot.load(snap); slot }
                None => Slot { m: Machine::new(snap.s, snap.io.clone(), snap.pages.concat()), pages: snap.pages.clone(), execs: snap.execs, lost: false },
            };
            let n = p.id();
            p.machines.insert(n, Some(slot));
            ok(n)
        }
        "hash" => { let m = &p.idle(id)?.as_ref().unwrap().m; ok(fnv(&[fnv(&m.s), fnv(&m.io), ram_hash(&m.ram)])) }
        "close" => { let slot = p.idle(id)?.take().unwrap(); p.machines.remove(&id); p.spare.push(slot); ok(0) }
        "drop" => { p.snaps.remove(&id).ok_or("no such snapshot")?; ok(0) }
        _ => return Err("unknown request"),
    }))
}

pub fn session(a: &[String]) {
    let mut m = machines(&a[0]).remove(0);
    let mut steps = to_prompt(&mut m);
    let mut slot = Slot::new(m);
    let a = slot.talk(format!("{SERVER}\n").as_bytes(), 100_000_000);
    if a.status != "ok" { panic!("the guest's shell did not start the server: {}", String::from_utf8_lossy(&a.text)); }
    steps += a.steps;
    let pool = Mutex::new(Pool { machines: HashMap::from([(0, Some(slot))]), ..Default::default() });
    answer("0", Answer { steps, ..ok(0) });
    let mut input = std::io::stdin().lock();
    std::thread::scope(|scope| {
        let mut line = String::new();
        while { line.clear(); input.read_line(&mut line).expect("stdin") > 0 } {
            let line = line.trim_end();
            match request(line, &mut input, &pool, scope) { Ok(None) => {} Ok(Some(a)) => answer(line.split(' ').next().unwrap(), a), Err(e) => answer(line.split(' ').next().unwrap(), error(e)) }
        }
    });
}
