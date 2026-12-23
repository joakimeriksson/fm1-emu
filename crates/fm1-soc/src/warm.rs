//! A warm list's file (`fm1_core::warm`): one per firmware, beside its flash save.
//! (`Machine::warm_record`, `warm_take` and `warm_apply` make and apply the list.)
//!
//! Text: a header `fm1-warm 1 build=<emulator build> fw=<key> sessions=<n>`, then one entry a line,
//! each after the number of the session that last recorded it. A file whose build or firmware key
//! is not the caller's is ignored (`load` says why) and replaced at the next `save`. `save` merges
//! what a session recorded into what the file held (the session's entries replace older ones of
//! the same block), leaves out a build that a compile of the same block implies, keeps at most
//! `cap` entries (the oldest sessions' go first) and writes a temporary file that it renames over
//! the old one.

pub use fm1_core::warm::{build_id, fnv, Entry, Kind, Stats, FNV0};
pub use fm1_core::warm_install_stats as install_stats;
use std::path::Path;

/// A list as read.
#[derive(Debug, Default)]
pub struct List {
    pub sessions: u32,
    /// (session that recorded it, entry)
    pub entries: Vec<(u32, Entry)>,
}

impl List {
    pub fn entries(&self) -> Vec<Entry> {
        self.entries.iter().map(|(_, e)| e.clone()).collect()
    }
}

/// The list in `path` for firmware `key` and this build. Ok(None): there is none; Err: there is a
/// file, but not one to use (why).
pub fn load(path: &Path, key: &str) -> Result<Option<List>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let mut lines = text.lines();
    let head = lines.next().unwrap_or("");
    let mut f = head.split_ascii_whitespace();
    if f.next() != Some("fm1-warm") || f.next() != Some("1") {
        return Err("not a warm list".into());
    }
    let mut list = List::default();
    let (mut build, mut fw) = ("", "");
    for x in f {
        if let Some(v) = x.strip_prefix("build=") {
            build = v;
        } else if let Some(v) = x.strip_prefix("fw=") {
            fw = v;
        } else if let Some(v) = x.strip_prefix("sessions=") {
            list.sessions = v.parse().map_err(|_| "bad header")?;
        }
    }
    if build != build_id() {
        return Err(format!("made by another emulator build ({build}, this is {})", build_id()));
    }
    if fw != key {
        return Err("made for another firmware".into());
    }
    for (i, l) in lines.enumerate() {
        let (n, rest) = l.split_once(' ').ok_or(format!("line {}: bad", i + 2))?;
        let n: u32 = n.parse().map_err(|_| format!("line {}: bad", i + 2))?;
        let e = Entry::parse(rest).ok_or(format!("line {}: bad", i + 2))?;
        list.entries.push((n, e));
    }
    Ok(Some(list))
}

/// What `save` wrote.
#[derive(Clone, Copy, Debug, Default)]
pub struct Saved {
    pub entries: usize,
    /// of them recorded by this session and not in the file before
    pub new: usize,
    pub dropped: usize,
    pub bytes: usize,
}

/// Merge `new` (a session's entries) into `old` (the file as `load` read it, if it could) and write
/// it to `path` for firmware `key`. At most `cap` entries are kept.
pub fn save(path: &Path, key: &str, old: Option<&List>, new: &[Entry], cap: usize) -> Result<Saved, String> {
    let sessions = old.map_or(0, |l| l.sessions) + 1;
    let mut at: std::collections::HashMap<fm1_core::warm::Key, usize> = std::collections::HashMap::new();
    let mut all: Vec<(u32, Entry)> = Vec::new();
    let mut saved = Saved::default();
    for (n, e) in old.map_or(&[][..], |l| &l.entries[..]) {
        if at.insert(e.key(), all.len()).is_none() {
            all.push((*n, e.clone()));
        }
    }
    for e in new {
        match at.get(&e.key()) {
            Some(&i) => all[i] = (sessions, e.clone()),
            None => {
                at.insert(e.key(), all.len());
                all.push((sessions, e.clone()));
                saved.new += 1;
            }
        }
    }
    // a compile of a block builds it: its build entry is not needed
    let compiled: std::collections::HashSet<_> = all.iter().filter(|(_, e)| e.kind == Kind::Code).map(|(_, e)| (e.core, e.pc, e.ram)).collect();
    let before = all.len();
    all.retain(|(_, e)| e.kind != Kind::Build || !compiled.contains(&(e.core, e.pc, e.ram)));
    saved.new -= saved.new.min(before - all.len());
    let pre = all.len();
    if all.len() > cap {
        // the oldest sessions' first (stable: within a session, the order they were recorded in)
        let mut order: Vec<usize> = (0..all.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(all[i].0));
        let keep: std::collections::HashSet<usize> = order.into_iter().take(cap).collect();
        let mut i = 0;
        all.retain(|_| {
            i += 1;
            keep.contains(&(i - 1))
        });
        saved.dropped = pre - all.len();
    }
    let mut text = format!("fm1-warm 1 build={} fw={key} sessions={sessions}\n", build_id());
    for (n, e) in &all {
        text.push_str(&format!("{n} {}\n", e.to_line()));
    }
    let temp = path.with_extension("warm-tmp");
    std::fs::write(&temp, &text).and_then(|_| std::fs::rename(&temp, path)).map_err(|e| format!("{}: {e}", path.display()))?;
    saved.entries = all.len();
    saved.bytes = text.len();
    Ok(saved)
}

/// FM1_WARM: "0" turns warm lists off (none applied, none written).
pub fn enabled() -> bool {
    std::env::var("FM1_WARM").map_or(true, |v| v != "0")
}
