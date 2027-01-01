//! Read-only guard, layer 1 (DESIGN.md §7): a keyword classifier over a T-SQL token
//! stream. It fails closed: any write keyword outside strings, comments and quoted names
//! blocks the batch unless its target is a temp table (#t) or table variable (@t).
//! Layer 2, the rolled-back wrapper transaction, lives in run.rs.
//!
//! The tokens are read as a stream and none is kept (plan-history.md 2.14), so the guard's memory
//! doesn't depend on what the input looks like: see `Guard` and `Lexer`.
//!
//! Its work is bounded as well (plan-history.md R18): see `Work`.
//!
//! The guard reduces accidents. It is not a security boundary: database permissions are.

use crate::config;
use std::borrow::Cow;
use std::cell::Cell;

#[derive(Debug, PartialEq, Eq)]
pub struct Blocked {
    /// 1-based line within the batch.
    pub line: u32,
    pub reason: String,
    /// How to get past the refusal; the output puts it after "nothing was run.".
    pub advice: String,
    /// Whether `--allow-write` lifts the refusal (it skips the classifier). `advice` then
    /// offers it, except for `FLUSH_PROC`, which is no use under a profile that refuses it
    /// (`advice_for`). False too for `wildcard_stats`: that call is no write, so the flag is no
    /// advice for it, though a run with writes allowed skips the classifier and so this check.
    /// And for `session_state`, which only `sqlh mcp` refuses, where the flag doesn't exist, and
    /// for `contention`, where something short of writing always does.
    pub lifted_by_write: bool,
    /// What to do short of writing, where there is something (`Use a #temp table`). For a
    /// refusal writing doesn't lift, the advice in `sqlh mcp`, which names no flag.
    pub instead: Option<String>,
}

impl Blocked {
    /// A refusal that `--allow-write` lifts, with nothing to try short of writing.
    fn write(line: u32, reason: String) -> Blocked {
        Blocked {
            line,
            reason,
            advice: WRITE_ADVICE.into(),
            lifted_by_write: true,
            instead: None,
        }
    }

    /// A refusal of what sqlh doesn't know to write, so it doesn't call it a write (decision 23).
    /// `tail` is the run's `Guard::as_written`.
    fn unknown(line: u32, reason: String, tail: &str) -> Blocked {
        Blocked {
            line,
            reason,
            advice: format!("Rerun with --allow-write{tail}"),
            lifted_by_write: true,
            instead: None,
        }
    }

    /// A refusal that `--allow-write` lifts, with `instead` to try first: the advice is
    /// `<instead>, or rerun with --allow-write<tail>`.
    fn write_or(line: u32, reason: String, instead: String, tail: &str) -> Blocked {
        Blocked {
            line,
            reason,
            advice: format!("{instead}, or rerun with --allow-write{tail}"),
            lifted_by_write: true,
            instead: Some(instead),
        }
    }

    /// The advice to print. Where writes are off for good (`off`), `--allow-write` can't help,
    /// so the advice never offers it: it says why writes are off, after what can be done
    /// instead. Under a profile whose `write_policy` is `deny`, `--allow-write` is a usage error
    /// (plan-history.md 2.16, from agent trial 2); `sqlh mcp` is read-only (owner decision 16).
    pub fn advice_for(&self, off: Option<&WritesOff>) -> String {
        // The reason, as a clause after what to try instead, and as a sentence on its own (the
        // program's name keeps its lower case).
        let (clause, sentence) = match off {
            Some(WritesOff::Mcp) if !self.lifted_by_write => {
                return self.instead.clone().unwrap_or_else(|| self.advice.clone());
            }
            Some(_) if !self.lifted_by_write => return self.advice.clone(),
            Some(WritesOff::Profile(profile)) => (
                format!("profile {profile} doesn't allow writes (write_policy = \"deny\")"),
                format!("Profile {profile} doesn't allow writes (write_policy = \"deny\")"),
            ),
            Some(WritesOff::Mcp) => (
                "sqlh mcp is read-only".into(),
                "sqlh mcp is read-only".into(),
            ),
            None => return self.advice.clone(),
        };
        match &self.instead {
            Some(instead) => format!("{instead}; {clause}"),
            None => sentence,
        }
    }
}

/// Why writes are off for a run, so that a refusal doesn't offer `--allow-write`
/// (`Blocked::advice_for`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WritesOff {
    /// The profile's `write_policy` is `deny` (its name).
    Profile(String),
    /// `sqlh mcp`, which only reads.
    Mcp,
}

/// Advice for the refusals that `--allow-write` resolves.
pub const WRITE_ADVICE: &str = "Rerun with --allow-write if the write is intended";

/// Which checks apply to a batch.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// `--allow-write` (or a profile allowing writes): skip the write classifier.
    pub writes: bool,
    /// `--check`: refuse anything that could switch compile-only mode off.
    pub compile_only: bool,
    /// `sqlh mcp`, whose session goes on to the next call: refuse the session state its reset
    /// isn't known to clear (decision 30(e)). The write classifier reads this, and writes are
    /// never allowed there (`mcp::for_read_tools`).
    pub reused_session: bool,
    /// The run's lock timeout in seconds, 0 for none: the most the SQL may set (decision 24).
    pub lock_timeout: u32,
    /// The run reads under SNAPSHOT (`config::Isolation`), so the SQL may name that level too.
    pub snapshot: bool,
}

impl Policy {
    /// True when no check applies, so the guard needn't run.
    pub fn is_open(self) -> bool {
        self.writes && !self.compile_only
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Bare identifier or keyword.
    Word,
    /// `@name` or `@@name`.
    Var,
    /// `#name` or `##name`.
    Temp,
    /// `[name]` or `"name"`.
    Quoted,
    Str,
    Num,
    Punct(char),
}

/// A token as a view of the input: nothing in it is copied.
#[derive(Clone, Copy, Debug)]
struct Token<'a> {
    kind: Kind,
    /// As written, delimiters included.
    text: &'a str,
    /// What a name is compared by, in any case: the text of a word, variable or temp table,
    /// and a quoted name without its delimiters (an unterminated one has no closing delimiter
    /// to strip; the server reports the syntax error). Empty for the other kinds.
    name: &'a str,
    line: u32,
}

impl Token<'_> {
    /// True for a bare word spelled `keyword` in any case; `keyword` is upper case.
    fn is_word(&self, keyword: &str) -> bool {
        self.kind == Kind::Word && self.name.eq_ignore_ascii_case(keyword)
    }

    /// True for a bare word that `spells` the word `keyword`, where the servers don't reserve the
    /// word and so compare it by collation (DESIGN.md §7).
    fn spells_word(&self, keyword: &str) -> bool {
        self.kind == Kind::Word && spells(self.name, keyword)
    }

    /// True for a name, bare or quoted, that could resolve to the object `name`.
    fn spells_name(&self, name: &str) -> bool {
        matches!(self.kind, Kind::Word | Kind::Quoted) && names(self.name, name)
    }
}

include!("guard_ignored.rs");

/// The most bytes a name can have: the servers refuse one over 128 UTF-16 units with error 103,
/// bare or quoted and whatever it is made of, and nothing in that batch runs. A UTF-16 unit is at
/// most 3 bytes of UTF-8. So a comparison never reads a longer name, which is what keeps its cost
/// bounded per token (`Work`) however many ignored characters a word is made of.
const NAME_MAX_BYTES: usize = 384;

/// ASCII as bytes to slice, so that one letter read from a character is a `&'static [u8]`, as two
/// are.
const ASCII: [u8; 128] = {
    let mut ascii = [0; 128];
    let mut i = 0;
    while i < 128 {
        ascii[i] = i as u8;
        i += 1;
    }
    ascii
};

fn ascii_letter(c: u32) -> Option<&'static [u8]> {
    ASCII.get(c as usize..=c as usize)
}

/// Whether the servers' comparison of a word skips `c`. The second arm isn't measured on a server:
/// the `_100` and `_140` collations ignore these too, where `SQL_Latin1_General_CP1_CI_AS` doesn't,
/// and refusing them costs nothing, since a word has to spell the keyword without them.
fn ignored_in_a_word(c: char) -> bool {
    if matches!(
        c,
        '\u{B3C}' | '\u{B3D}' | '\u{DCA}' | '\u{ECC}' | '\u{200C}'
    ) {
        return true;
    }
    let Ok(c) = u16::try_from(c as u32) else {
        // The supplementary planes aren't skipped: a pair in a word is the servers' error 102.
        return false;
    };
    let at = IGNORED_IN_A_WORD.partition_point(|&(_, to)| to < c);
    IGNORED_IN_A_WORD
        .get(at)
        .is_some_and(|&(from, _)| from <= c)
}

/// The letters a character beyond ASCII stands for, in SQL_Latin1_General_CP1_CI_AS: small capitals
/// and ligatures (DESIGN.md §7). `N'n' = U+0274` and `N'oe' = U+0153`, among all of the BMP.
fn stands_for(c: char) -> Option<&'static [u8]> {
    Some(match c {
        '\u{262}' => b"G",
        '\u{26A}' => b"I",
        '\u{274}' => b"N",
        '\u{280}' => b"R",
        '\u{28F}' => b"Y",
        '\u{299}' => b"B",
        '\u{29C}' => b"H",
        '\u{29F}' => b"L",
        '\u{C6}' | '\u{E6}' => b"AE",
        '\u{DE}' | '\u{FE}' => b"TH",
        '\u{DF}' => b"SS",
        '\u{132}' | '\u{133}' => b"IJ",
        '\u{152}' | '\u{153}' => b"OE",
        '\u{1C7}'..='\u{1C9}' => b"LJ",
        '\u{1CA}'..='\u{1CC}' => b"NJ",
        '\u{1F1}'..='\u{1F3}' => b"DZ",
        '\u{FB00}' => b"FF",
        '\u{FB01}' => b"FI",
        '\u{FB02}' => b"FL",
        '\u{FB06}' => b"ST",
        _ => return None,
    })
}

/// The servers read one of these in a word as the letter before it again, past whatever they ignore
/// between the two: `SYM<c>ETRIC` is `SYMMETRIC` and `SHOWPLAN_A<U+029F><c>` is `SHOWPLAN_ALL`, so
/// `c` takes the place of the second of two letters that match (DESIGN.md §7). First in a word, it
/// is no letter at all.
fn is_repeat_mark(c: char) -> bool {
    matches!(
        c,
        '\u{651}'
            | '\u{3031}'
            | '\u{309D}'
            | '\u{30FC}'
            | '\u{30FD}'
            | '\u{FE7C}'
            | '\u{FE7D}'
            | '\u{FF70}'
    )
}

/// What the parser reads `c` as in a word it doesn't reserve, where `before` is the last letter read
/// so far, or `None` if the word can't be a keyword then. Measured for every BMP code point inside a
/// word and in the places DESIGN.md §7 lists, on both servers: not a full-width form or a
/// superscript (`SET NOEXEC` so spelled is error 195, though the `=` of the same collation takes
/// both), and nothing else found, so `UPDATE时间` and `NOEXEC` with a combining accent are names.
fn word_letters(c: char, before: Option<u8>) -> Option<&'static [u8]> {
    if c.is_ascii() {
        ascii_letter(c as u32)
    } else if ignored_in_a_word(c) {
        Some(&[])
    } else if is_repeat_mark(c) {
        before.and_then(|letter| ascii_letter(letter.into()))
    } else {
        stands_for(c)
    }
}

/// What the mode of `PHYSICAL_STATS` reads `c` as, which doesn't follow the database's collation
/// (measured, DESIGN.md §7). Wider than a word: it takes full-width forms, and a string
/// can hold what a word can't, so everything else beyond ASCII is nothing. That takes in a repeat
/// mark, which can't matter here: neither mode has two letters that match. Only a refusal goes by
/// this, and the servers answer any other mode with error 2561.
fn mode_letters(c: char, _before: Option<u8>) -> Option<&'static [u8]> {
    match c {
        c if c.is_ascii() => ascii_letter(c as u32),
        '\u{FF01}'..='\u{FF5E}' => ascii_letter(c as u32 - 0xFEE0),
        '\u{207F}' => Some(b"N"),
        c => Some(stands_for(c).unwrap_or(&[])),
    }
}

/// Whether `name` reads as `keyword` (upper case) in any case, with trailing spaces (`[sys ]` is
/// `sys`), each character as `read` takes it. Only for what a match refuses or reports: a match
/// that lets something through or turns a report off would make a new way past it.
fn reads_as(
    name: &str,
    keyword: &str,
    read: fn(char, Option<u8>) -> Option<&'static [u8]>,
) -> bool {
    let name = name.trim_end_matches(' ');
    if name.eq_ignore_ascii_case(keyword) {
        return true;
    }
    if name.is_ascii() {
        return false;
    }
    let mut rest = keyword.as_bytes();
    let mut before = None;
    for c in name.chars() {
        let Some(letters) = read(c, before) else {
            return false;
        };
        before = letters.last().copied().or(before);
        for letter in letters {
            match rest.split_first() {
                Some((first, tail)) if first.eq_ignore_ascii_case(letter) => rest = tail,
                None if *letter == b' ' => {}
                _ => return false,
            }
        }
    }
    rest.is_empty()
}

/// Whether the servers read the word `name` as `keyword`, one they don't reserve and so compare by
/// collation (DESIGN.md §7).
fn spells(name: &str, keyword: &str) -> bool {
    name.len() <= NAME_MAX_BYTES && reads_as(name, keyword, word_letters)
}

/// Whether `name` could resolve to the object `object` (upper case). Resolving follows the database's
/// collation, and one server's databases can each have their own: 893 one-character spellings of
/// `PHYSICAL_STATS` and `SYS` resolve under `Latin1_General_100_CI_AI`, 118 under
/// `SQL_Latin1_General_CP1_CI_AS` (DESIGN.md §7). So there is no table of what folds to what: a byte
/// beyond ASCII stands for any number of the object's letters, none included. ASCII must spell the
/// letters in order, in any case, so an ordinary name is compared as it always was; collations that
/// fold ASCII itself (DESIGN.md §7) aren't covered. Only decision 30(d)'s refusal goes by this, and
/// its call's shape is what keeps a real read out of it.
///
/// Each run of ASCII is found once, its place only ever moving on, so a name costs its own length
/// and at most the square of the object's, however the two are mixed.
fn names(name: &str, object: &str) -> bool {
    if name.len() > NAME_MAX_BYTES {
        return false;
    }
    let stands_in = |byte: &u8| !byte.is_ascii();
    let name = name.as_bytes();
    // Every word of a batch comes here, and almost all stop at this.
    if let (Some(first), Some(letter)) = (name.first(), object.as_bytes().first())
        && !stands_in(first)
        && !first.eq_ignore_ascii_case(letter)
    {
        return false;
    }
    // After the last letter of ASCII, spaces are trailing ones, whatever else is among them.
    let end = name
        .iter()
        .rposition(|byte| *byte != b' ' && !stands_in(byte))
        .map_or(0, |last| last + 1);
    let (spelled, tail) = name.split_at(end);
    let takes_the_rest = tail.first().is_some_and(stands_in);
    let mut runs = spelled.split(stands_in);
    let Some(mut letters) = runs
        .next()
        .and_then(|first| after_run(object.as_bytes(), first))
    else {
        return false;
    };
    let last = if takes_the_rest {
        None
    } else {
        runs.next_back()
    };
    for run in runs {
        // The leftmost place leaves the most letters for the runs after this one.
        let found = (0..=letters.len()).find_map(|at| after_run(letters.get(at..)?, run));
        let Some(rest) = found else {
            return false;
        };
        letters = rest;
    }
    match last {
        Some(run) => letters
            .len()
            .checked_sub(run.len())
            .and_then(|at| after_run(letters.get(at..)?, run))
            .is_some(),
        None => takes_the_rest || letters.is_empty(),
    }
}

/// Whether at least half of `object`'s letters are in `name` as characters known to read as a
/// letter: ASCII, a full-width form, a small capital or a ligature. `names` alone lets a name
/// beyond ASCII stand for any object, which a call's shape kept out of decision 30(d)'s refusal;
/// a call of `READS_A_URL` has no such shape, so without this every call of `<U+8868>.<U+95A2>(1)`
/// would be refused. A full-width spelling of the whole name resolves (`OBJECT_ID`, measured on
/// SQL Server 2025 in `SQL_Latin1_General_CP1_CI_AS`), so it counts.
fn mostly_spelled(name: &str, object: &str) -> bool {
    let known: usize = name
        .trim_end_matches(' ')
        .chars()
        .map(|c| match c {
            c if c.is_ascii() => 1,
            '\u{FF01}'..='\u{FF5E}' => 1,
            c => stands_for(c).map_or(0, <[u8]>::len),
        })
        .sum();
    known * 2 >= object.len()
}

/// `letters` past `run`, if they start with it in any case.
fn after_run<'l>(letters: &'l [u8], run: &[u8]) -> Option<&'l [u8]> {
    let (start, rest) = letters.split_at_checked(run.len())?;
    start.eq_ignore_ascii_case(run).then_some(rest)
}

/// How a listed procedure's name is qualified (`Guard::local_system_qualifier`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Qualifier {
    /// Bare, `sys.`, `master.sys.`, `master.dbo.` or `master..`, its schema in lower case.
    Local,
    /// One of those with `sys` or `dbo` in another case.
    Cased,
    /// Any other: another schema, database or server.
    Other,
}

/// The entry of `list` (upper case) that `name` spells in any case.
fn find_entry<'l>(list: &[&'l str], name: &str) -> Option<&'l str> {
    list.iter()
        .copied()
        .find(|entry| entry.eq_ignore_ascii_case(name))
}

fn in_list(list: &[&str], name: &str) -> bool {
    find_entry(list, name).is_some()
}

/// The longest word the main loop acts on through `keyword`: OPENDATASOURCE, with 14 letters.
/// `SENDS_TEXT_OUT` is longer, so `keyword` gives "" for it, and its arm reads the token.
const KEYWORD_MAX: usize = 16;

/// The words the `match`es on `keyword` act on that the servers don't reserve (measured on both,
/// DESIGN.md §7). They reserve every other, so with a character beyond ASCII that one is a name,
/// or their syntax error: it mustn't refuse a read as a write (`Dele<U+0301>te` as an alias) or
/// turn the note off (`DISTINCT<U+200D>` as one). `HOLDLOCK` is the exception: reserved, but SQL
/// Server 2025 takes `WITH (HOLDLOCK<U+200D>)` as the hint all the same (2016: error 321).
const COLLATED: &[&str] = &[
    "CONVERSATION",
    "DISABLE",
    "ENABLE",
    "HOLDLOCK",
    "MERGE",
    "NEXT",
    "NOLOCK",
    "READUNCOMMITTED",
    "RECEIVE",
    "REPEATABLEREAD",
    "SEND",
    "SERIALIZABLE",
    "TABLOCKX",
    "UPDLOCK",
    "XLOCK",
];

/// `name` in ASCII upper case, for a `match` on keywords. A word too long to be one gives "", which
/// no arm matches, so a long word costs nothing, and so does a word with a letter beyond ASCII,
/// which only `word_letters` can make a keyword of, and only one of `COLLATED`.
fn keyword<'b>(name: &str, buf: &'b mut [u8; KEYWORD_MAX]) -> &'b str {
    if name.is_ascii() {
        let Some(room) = buf.get_mut(..name.len()) else {
            return "";
        };
        room.copy_from_slice(name.as_bytes());
        room.make_ascii_uppercase();
        // Upper-casing ASCII letters keeps valid UTF-8 valid, so this does not fail.
        return std::str::from_utf8(room).unwrap_or("");
    }
    if name.len() > NAME_MAX_BYTES {
        return "";
    }
    let mut len = 0;
    let mut before = None;
    for c in name.chars() {
        let Some(letters) = word_letters(c, before) else {
            return "";
        };
        before = letters.last().copied().or(before);
        for &letter in letters {
            let Some(slot) = buf.get_mut(len) else {
                return "";
            };
            *slot = letter;
            len += 1;
        }
    }
    let Some(room) = buf.get_mut(..len) else {
        return "";
    };
    room.make_ascii_uppercase();
    match std::str::from_utf8(room) {
        Ok(word) if COLLATED.contains(&word) => word,
        _ => "",
    }
}

/// A word blocked like those of `BLOCKED` that writes nothing, so its refusal says what it does
/// instead: on SQL Server 2025 this function can send its text to an outside endpoint, which no
/// rollback calls back (decision 55, DESIGN.md §7). The servers reach it by this bare word alone, in
/// any case, so it goes by `Token::is_word`: no BMP code point in any place in it reaches the
/// function, each being one of their errors.
const SENDS_TEXT_OUT: &str = "AI_GENERATE_EMBEDDINGS";

/// A system function whose one argument is a URL it reads from (`OpenRowset(TABLE
/// LEDGER_DIGESTS_FROM_URL, @path)`), so a query's text can leave in the URL, with nothing a DBA
/// set up in its way (decision 56, DESIGN.md §7). Bare, `master..`, `sqlh_test.sys.` and
/// `[sys].[...]` all resolve to it, so its call goes by the last part of the name, by `names` and
/// `mostly_spelled`; a column of that name, with no `(` after it, passes.
const READS_A_URL: &str = "FN_LEDGER_RETRIEVE_DIGESTS_FROM_URL";

/// Words that block outright in read-only mode.
const BLOCKED: &[&str] = &[
    "BACKUP",
    "BULK",
    "CHECKPOINT",
    "COMMIT",
    "CONVERSATION",
    "DENY",
    "DISABLE",
    "ENABLE",
    "GRANT",
    "KILL",
    "MERGE",
    "OPENDATASOURCE",
    "OPENQUERY",
    "OPENROWSET",
    "RECEIVE",
    "RECONFIGURE",
    "RESTORE",
    "REVOKE",
    "ROLLBACK",
    "SAVE",
    "SEND",
    "SETUSER",
    "SHUTDOWN",
    "UPDATETEXT",
    "WAITFOR",
    "WRITETEXT",
];

/// The table hints that hold locks past their statement: inside the wrapper, to the run's end
/// (decision 24, DESIGN.md §7). `TABLOCK` alone isn't one: READ COMMITTED lets its lock go when
/// the statement finishes (both servers).
const LOCK_HINTS: &[&str] = &[
    "HOLDLOCK",
    "REPEATABLEREAD",
    "SERIALIZABLE",
    "TABLOCKX",
    "UPDLOCK",
    "XLOCK",
];

/// The most a run without a lock timeout lets the SQL set, in milliseconds (decision 24).
const LOCK_TIMEOUT_CAP_MS: i64 = config::DEFAULT_LOCK_TIMEOUT as i64 * 1000;

/// Read-only system procedures that may be executed, each named exactly: a prefix such as
/// `xp_` would also admit `xp_cmdshell` and `xp_instance_regwrite`. A procedure is here
/// because it only reads, not because a login may run it: that is the server's call (PLAN.md,
/// Phase 6). Those whose arguments decide whether they only read are in `ARG_CHECKS` too.
const PROCS: &[&str] = &[
    "SP_AUTOSTATS",
    "SP_CHANGE_USERS_LOGIN",
    "SP_COLUMNS",
    "SP_CONFIGURE",
    "SP_DATABASES",
    "SP_DATATYPE_INFO",
    "SP_DBFIXEDROLEPERMISSION",
    "SP_DEPENDS",
    "SP_DESCRIBE_FIRST_RESULT_SET",
    "SP_DESCRIBE_UNDECLARED_PARAMETERS",
    "SP_ENUMERRORLOGS",
    "SP_FKEYS",
    "SP_HELP",
    "SP_HELPCONSTRAINT",
    "SP_HELPDB",
    "SP_HELPFILE",
    "SP_HELPFILEGROUP",
    "SP_HELPINDEX",
    "SP_HELPLINKEDSRVLOGIN",
    "SP_HELPLOGINS",
    "SP_HELPNTGROUP",
    "SP_HELPROLE",
    "SP_HELPROLEMEMBER",
    "SP_HELPROTECT",
    "SP_HELPSERVER",
    "SP_HELPSRVROLE",
    "SP_HELPSRVROLEMEMBER",
    "SP_HELPSTATS",
    "SP_HELPTEXT",
    "SP_HELPTRIGGER",
    "SP_HELPUSER",
    "SP_LINKEDSERVERS",
    "SP_LOCK",
    "SP_PKEYS",
    "SP_READERRORLOG",
    "SP_SERVER_DIAGNOSTICS",
    "SP_SERVER_INFO",
    "SP_SPACEUSED",
    "SP_SPECIAL_COLUMNS",
    "SP_SPROC_COLUMNS",
    "SP_SRVROLEPERMISSION",
    "SP_STORED_PROCEDURES",
    "SP_TABLES",
    "SP_WHO",
    "SP_WHO2",
    "XP_FIXEDDRIVES",
    "XP_INSTANCE_REGREAD",
    "XP_MSVER",
    "XP_READERRORLOG",
];

/// Read-only Agent and Database Mail procedures (the msdb rule, decision 26(a)). They exist only
/// in msdb, so only `msdb.dbo.<name>` is taken: a bare name would find none, or a user's
/// procedure of that name in the current database.
const MSDB_PROCS: &[&str] = &[
    "SP_HELP_ALERT",
    "SP_HELP_JOB",
    "SP_HELP_JOBACTIVITY",
    "SP_HELP_JOBHISTORY",
    "SP_HELP_JOBSTEP",
    "SP_HELP_OPERATOR",
    "SYSMAIL_HELP_QUEUE_SP",
    "SYSMAIL_HELP_STATUS_SP",
];

/// An allowlisted procedure whose arguments decide whether it only reads.
struct ArgCheck {
    /// The procedure, upper case, as in `PROCS`.
    name: &'static str,
    rule: ArgRule,
    /// Why the call is refused when its arguments break the rule.
    reason: &'static str,
    /// What to do instead.
    instead: &'static str,
    /// Whether the refusal offers `--allow-write`: not for one that is no write.
    offers_write: bool,
}

/// What a call's arguments must be (`Guard::breaks`). A value is taken only as one literal token,
/// compared in ASCII: what the servers would read the same by collation is refused, which can only
/// refuse more.
enum ArgRule {
    /// No `param`, named or as the second positional argument, unless its value is a string
    /// literal that is one of `unless` (upper case), in any case.
    Without {
        param: &'static str,
        unless: &'static [&'static str],
    },
    /// No argument (when `optional`), or exactly one: `param`, named or positional, whose value is
    /// `value`.
    Only {
        param: &'static str,
        value: Literal,
        optional: bool,
    },
}

/// A value `ArgRule::Only` takes.
#[derive(Clone, Copy)]
enum Literal {
    /// The number `0`, so written.
    Zero,
    /// A string literal, with or without the `N`, that is this word (upper case) in any case.
    Str(&'static str),
}

impl Literal {
    fn is(self, token: &Token<'_>) -> bool {
        match self {
            Literal::Zero => token.kind == Kind::Num && token.text == "0",
            Literal::Str(word) => is_string(token, word),
        }
    }
}

/// Whether `token` is a string literal (not a `"..."` one) holding `word` (upper case), in any case.
fn is_string(token: &Token<'_>, word: &str) -> bool {
    token.kind == Kind::Str
        && string_value(token).is_some_and(|(value, _)| value.eq_ignore_ascii_case(word))
}

const ARG_CHECKS: &[ArgCheck] = &[
    ArgCheck {
        name: "SP_CONFIGURE",
        rule: ArgRule::Without {
            param: "@CONFIGVALUE",
            unless: &[],
        },
        reason: "sp_configure with @configvalue (named, or as the second argument) changes a \
                 server setting",
        instead: "Read sys.configurations to see every setting, advanced ones too",
        offers_write: true,
    },
    ArgCheck {
        name: "SP_SPACEUSED",
        rule: ArgRule::Without {
            param: "@UPDATEUSAGE",
            unless: &["FALSE"],
        },
        reason: "sp_spaceused with @updateusage other than 'false' (named, or as the second \
                 argument) runs DBCC UPDATEUSAGE, which writes",
        instead: "Leave @updateusage out, or pass 'false', to only read sizes",
        offers_write: true,
    },
    // The display form; `@flagc` turns automatic statistics updates on or off.
    ArgCheck {
        name: "SP_AUTOSTATS",
        rule: ArgRule::Without {
            param: "@FLAGC",
            unless: &[],
        },
        reason: "sp_autostats with @flagc (named, or as the second argument) turns automatic \
                 statistics updates on or off",
        instead: "Leave @flagc out to only list the settings",
        offers_write: true,
    },
    // With a repeat interval of 5 or more it reports again and again and never ends: a wait of
    // the caller's choosing (command-categories.md §6.4). The one-shot form takes about 5 s on the
    // server (5,005 to 5,043 ms on SQL Server 2016 and 2025, §10 item 4), allowed in sqlh mcp too
    // (decision 26(a1)).
    ArgCheck {
        name: "SP_SERVER_DIAGNOSTICS",
        rule: ArgRule::Only {
            param: "@REPEAT_INTERVAL",
            value: Literal::Zero,
            optional: true,
        },
        reason: "sp_server_diagnostics reports once only with a repeat interval of 0: from 5 s \
                 up it reports again and again and never ends",
        instead: "Leave @repeat_interval out, or pass 0, for one report",
        offers_write: false,
    },
    // Its other actions map users to logins; `Report` only lists orphaned users, and refuses any
    // other argument with it (its source, read on both servers).
    ArgCheck {
        name: "SP_CHANGE_USERS_LOGIN",
        rule: ArgRule::Only {
            param: "@ACTION",
            value: Literal::Str("REPORT"),
            optional: false,
        },
        reason: "sp_change_users_login with anything but 'Report' alone changes which login a \
                 user maps to",
        instead: "Pass only 'Report' to list the orphaned users",
        offers_write: true,
    },
];

/// The words of `STATEMENT_START` that T-SQL doesn't reserve, so a procedure's argument may
/// be one of them written bare, as a string (`EXEC sp_configure GET, 1`). Where an argument's
/// value goes, `breaks` reads one as the value, not as the next statement. That can
/// only refuse more: the main loop still checks every token, and a statement one of them
/// starts there is refused anyway (`BLOCKED`, or `GET` and `MOVE`, which start only
/// `CONVERSATION` statements) or is no statement (`THROW` must follow a `;`, which ends the
/// scan).
const UNRESERVED_STARTS: &[&str] = &[
    "DISABLE", "ENABLE", "GET", "MOVE", "RECEIVE", "SEND", "THROW",
];

/// `sp_query_store_flush_db`, whose reason for being run is served by a read, so its refusal
/// points there and offers no flag (decision 23, command-categories.md §3.2, F3).
const FLUSH_PROC: &str = "SP_QUERY_STORE_FLUSH_DB";
const FLUSH_INSTEAD: &str = "Read sys.query_store_runtime_stats instead: it has the rows not yet \
                             flushed too; aggregate by plan_id, execution_type and \
                             runtime_stats_interval_id";

/// The function one call of which `wildcard_stats` refuses, by the last part of its name.
const PHYSICAL_STATS: &str = "DM_DB_INDEX_PHYSICAL_STATS";

/// What a call of `PHYSICAL_STATS` made of its arguments (`read_stats_call`).
#[derive(Debug, PartialEq, Eq)]
enum StatsCall {
    Other,
    /// All databases, in this mode.
    Wildcard(&'static str),
    /// Its arguments name the function more than `MAX_STATS_NAMED` times.
    TooNested,
}

/// How far the tokens just read have come towards a call of `PHYSICAL_STATS`, each with the line of
/// its `sys`. Followed in the pass rather than looked for ahead of a `sys`: a name beyond ASCII can
/// be that `sys`, and a lookahead on each would read such text twice. `sys.` is the only way to the
/// function, with a database in front or not: the server answers a bare, `dbo.` or `master..` name
/// with error 208. A name can be both parts at once (`<U+00E9>.<U+00E9>.<U+00E9>(`).
#[derive(Default)]
struct StatsCallSeen {
    sys: Option<u32>,
    dot: Option<u32>,
    name: Option<u32>,
}

impl StatsCallSeen {
    /// The line of the call's `sys`, if `token` is the `(` of such a call.
    fn read(&mut self, token: &Token<'_>) -> Option<u32> {
        let (sys, dot, name) = (self.sys.take(), self.dot.take(), self.name.take());
        match token.kind {
            Kind::Punct('.') => self.dot = sys,
            Kind::Punct('(') => return name,
            Kind::Word | Kind::Quoted => {
                if token.spells_name("SYS") {
                    self.sys = Some(token.line);
                }
                if dot.is_some() && token.spells_name(PHYSICAL_STATS) {
                    self.name = dot;
                }
            }
            _ => {}
        }
        None
    }
}

/// The refusal, if any, of the call of `PHYSICAL_STATS` whose `sys` is on `line`; `lex` is just past
/// its `(`.
fn check_physical_stats(line: u32, lex: &Lexer<'_>) -> Result<(), Blocked> {
    match read_stats_call(lex.clone()) {
        StatsCall::Other => Ok(()),
        StatsCall::Wildcard(mode) => Err(wildcard_stats(line, mode)),
        StatsCall::TooNested => Err(too_complex(
            line,
            &format!(
                "the arguments of sys.dm_db_index_physical_stats name it more than \
                 {MAX_STATS_NAMED} times"
            ),
        )),
    }
}

/// Reads a call of `PHYSICAL_STATS`, from just past its `(`. Only the literal is looked for, as
/// decision 30(d) has it: an expression in the first or the fifth place is left to the server. The
/// sign of a number is part of the literal, as the servers' documentation has it, and that of
/// anything else makes an expression (DESIGN.md §7).
///
/// Only the second to the fourth arguments are read to their end. A scan stops at the first
/// token of the first or the fifth that isn't its literal, and a call's own `sys` is such a token,
/// so a scan reads past another call only in those three, where it counts them. So no token is
/// read by more than `MAX_STATS_NAMED + 1` scans and the work stays linear, as in
/// `Guard::breaks`. Only a name with its `(` counts, which is all that starts a scan: any name
/// beyond ASCII spells this one (`names`), and a subquery of such columns is no call.
fn read_stats_call(scan: Lexer<'_>) -> StatsCall {
    let mut depth = 0usize;
    let mut argument = 0;
    let mut literal_read = false;
    let mut signed = false;
    let mut after_point = false;
    let mut mode = None;
    let mut named = 0;
    let mut after_a_name = false;
    for t in scan {
        if after_a_name && t.kind == Kind::Punct('(') {
            named += 1;
            if named > MAX_STATS_NAMED {
                return StatsCall::TooNested;
            }
        }
        after_a_name = (1..=3).contains(&argument) && t.spells_name(PHYSICAL_STATS);
        match t.kind {
            Kind::Punct('(') => depth += 1,
            Kind::Punct(')') if depth > 0 => depth -= 1,
            Kind::Punct(')') => return mode.map_or(StatsCall::Other, StatsCall::Wildcard),
            // Six arguments are the server's error to report.
            Kind::Punct(',') if depth == 0 && argument == 4 => return StatsCall::Other,
            Kind::Punct(',') if depth == 0 => {
                argument += 1;
                literal_read = false;
            }
            _ if (1..=3).contains(&argument) => {}
            // A second token makes it an expression (`NULL + 1`).
            _ if literal_read => return StatsCall::Other,
            _ if argument == 0 => match t.kind {
                Kind::Punct('+' | '-') if !after_point => signed = true,
                // The lexer reads the point of `.5` as a token of its own.
                Kind::Punct('.') if !after_point => after_point = true,
                _ if means_every_database(&t, signed, after_point) => literal_read = true,
                _ => return StatsCall::Other,
            },
            _ => {
                mode = stats_mode(&t);
                if mode.is_none() {
                    return StatsCall::Other;
                }
                literal_read = true;
            }
        }
    }
    StatsCall::Other
}

/// Whether `token`, as the first argument with what came before it, is a literal the servers take
/// as every database: `NULL` and `DEFAULT`, or whatever converts to the `smallint` 0 (measured on
/// both servers, DESIGN.md §7).
fn means_every_database(token: &Token<'_>, signed: bool, after_point: bool) -> bool {
    match token.kind {
        Kind::Num => number_is_zero(token.text, after_point),
        _ if signed || after_point => false,
        Kind::Word => token.is_word("NULL") || token.is_word("DEFAULT"),
        _ => string_value(token)
            .is_some_and(|(value, national)| string_is_zero(value.as_bytes(), national)),
    }
}

/// Whether a number, `money` or binary literal converts to the `smallint` 0: only the last two
/// bytes of a binary literal count, and a number's fraction is cut.
fn number_is_zero(text: &str, after_point: bool) -> bool {
    match text.as_bytes() {
        [b'0', b'x' | b'X', digits @ ..] => {
            !after_point
                && digits
                    .iter()
                    .rev()
                    .filter(|digit| digit.is_ascii_hexdigit())
                    .take(4)
                    .all(|digit| *digit == b'0')
        }
        [first, ..] if first.is_ascii_digit() => is_below_one(text, after_point),
        _ => !after_point && money_rounds_to_zero(text),
    }
}

/// Whether a number is under 1, with no arithmetic that could lose it: `1e-400` is, and `0.1e1`
/// isn't. A float that rounds up to 1 counts as under it (`0.99999999999999999999e0`), though the
/// servers read it as database 1: a refusal that costs only a rewrite of what nobody writes.
fn is_below_one(number: &str, after_point: bool) -> bool {
    let (mantissa, exponent) = number.split_once(['e', 'E']).unwrap_or((number, ""));
    let (whole, fraction) = if after_point {
        ("", mantissa)
    } else {
        mantissa.split_once('.').unwrap_or((mantissa, ""))
    };
    let not_zero = |digit: u8| digit != b'0';
    let power_of_first_digit = if let Some(at) = whole.bytes().position(not_zero) {
        (whole.len() - at - 1) as i64
    } else if let Some(at) = fraction.bytes().position(not_zero) {
        -(at as i64) - 1
    } else {
        return true;
    };
    let size = |digits: &str| {
        digits.bytes().fold(0i64, |size, digit| {
            size.saturating_mul(10)
                .saturating_add(i64::from(digit - b'0'))
        })
    };
    let exponent = match exponent.strip_prefix('-') {
        Some(digits) => -size(digits),
        None => size(exponent.strip_prefix('+').unwrap_or(exponent)),
    };
    power_of_first_digit.saturating_add(exponent) < 0
}

/// Whether a `money` literal rounds to 0: it keeps four decimals and then rounds, so `$.49994` is 0
/// and `$.49995` is 1. What follows the currency is `money_end`'s: spaces, a sign, a number.
fn money_rounds_to_zero(text: &str) -> bool {
    let mut after_currency = text.chars();
    after_currency.next();
    let number = after_currency.as_str().trim_start_matches(' ');
    let number = number.strip_prefix(['+', '-']).unwrap_or(number);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    whole.bytes().all(|digit| digit == b'0')
        && fraction
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(5)
            .fold(0, |first_five, digit| {
                first_five * 10 + u32::from(digit - b'0')
            })
            < 49_995
}

/// Whether a string converts to the `smallint` 0: spaces (U+0020 only) around at most one sign and
/// any number of zeros, of which it needs none (`''`, `'+'`, `' - 0 '`). Without the `N` it goes to
/// the database's code page first, by best fit, so `'<U+FF10>'` and `'<U+3000>'` are 0, and which
/// characters do that depends on the code page: any character beyond ASCII counts, as in
/// `best_fits`. That takes in what converts to another number (`'<U+FF11>'`, database 1) and what
/// the servers answer with error 245.
fn string_is_zero(value: &[u8], national: bool) -> bool {
    let (mut sign, mut zeros, mut ended) = (false, false, false);
    value.iter().all(|byte| match byte {
        b' ' => {
            ended = zeros;
            true
        }
        b'+' | b'-' if !sign && !zeros => {
            sign = true;
            true
        }
        b'0' if !ended => {
            zeros = true;
            true
        }
        byte => !national && !byte.is_ascii(),
    })
}

/// The text of a string literal, and whether it has the `N`. It may be split by a backslash at a
/// line's end, and be `"0"` or `"DETAILED"` under `SET QUOTED_IDENTIFIER OFF`, which is not
/// tracked; with that on it would be a column, which this call has no reason to be given.
fn string_value<'t>(token: &Token<'t>) -> Option<(Cow<'t, str>, bool)> {
    let (value, national) = match token.kind {
        Kind::Str => {
            let national = token.text.strip_prefix(['N', 'n']);
            let quoted = national.unwrap_or(token.text);
            (
                quoted.strip_prefix('\'')?.strip_suffix('\'')?,
                national.is_some(),
            )
        }
        Kind::Quoted if token.text.starts_with('"') => (token.name, false),
        _ => return None,
    };
    let value = if value.contains('\\') {
        Cow::Owned(value.replace("\\\r\n", "").replace("\\\n", ""))
    } else {
        Cow::Borrowed(value)
    };
    Some((value, national))
}

/// The mode that scans, if `token` is the literal of one, in a string or in binary.
fn stats_mode(token: &Token<'_>) -> Option<&'static str> {
    if token.kind == Kind::Num {
        let digits = token
            .text
            .strip_prefix("0x")
            .or_else(|| token.text.strip_prefix("0X"))?;
        // Binary goes to `nvarchar` by no code page, so best fit has no part in it: `D<U+0112>TAILED`
        // in binary is error 2561 where the string without the `N` scans.
        let value = binary_as_text(digits);
        return scanning_mode(&value, |value, mode| reads_as(value, mode, mode_letters));
    }
    scanning_mode(&string_value(token)?.0, |value, mode| {
        reads_as(value, mode, mode_letters) || best_fits(value, mode)
    })
}

/// What the servers read a binary literal as, up to the mode's `nvarchar(20)`, whose length is all
/// that is read of the rest: UTF-16 LE, where a last byte on its own is a unit whose high byte is 0
/// (`N'DETAILE'` and `0x44` scan). Odd digits have a 0 put in front, and a lone surrogate reads as
/// nothing, as U+FFFD does (`mode_letters`).
fn binary_as_text(digits: &str) -> String {
    let mut nibbles = digits
        .bytes()
        .filter_map(|digit| char::from(digit).to_digit(16));
    let mut padded = nibbles.clone().count() % 2 == 1;
    let mut bytes = std::iter::from_fn(move || {
        let high = if std::mem::take(&mut padded) {
            0
        } else {
            nibbles.next()?
        };
        Some(high << 4 | nibbles.next()?)
    });
    let units = std::iter::from_fn(move || {
        let low = bytes.next()?;
        Some((bytes.next().unwrap_or(0) << 8 | low) as u16)
    })
    .take(STATS_MODE_UNITS);
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// The mode that scans, if `value` reads as one by `reads`, as the function's parameter has it.
fn scanning_mode(value: &str, reads: impl Fn(&str, &str) -> bool) -> Option<&'static str> {
    let value = cut_to_units(value, STATS_MODE_UNITS);
    // The function reads its mode up to a NUL: `'DETAILED<NUL>zz'` scans.
    let value = value.split('\0').next().unwrap_or(value);
    ["DETAILED", "SAMPLED"]
        .into_iter()
        .find(|mode| reads(value, mode))
}

/// The mode's parameter is `nvarchar(20)`, and the servers cut a longer literal without a word:
/// `'DETAILED            zz'` scans.
const STATS_MODE_UNITS: usize = 20;

/// `text` up to `units` UTF-16 units.
fn cut_to_units(text: &str, units: usize) -> &str {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        seen += c.len_utf16();
        if seen > units {
            return text.get(..at).unwrap_or(text);
        }
    }
    text
}

/// Whether a literal could convert to `mode`: a string without the `N` goes to the database's code
/// page first, by best fit, so `'D<U+0112>TAILED'` scans, and which characters do depends on the
/// code page. So any character beyond ASCII counts as the letter in its place. The servers answer
/// any other mode with error 2561, so this refuses nothing that would run.
fn best_fits(value: &str, mode: &str) -> bool {
    let value = value.trim_end_matches(' ');
    let mut letters = mode.chars();
    value.chars().all(|c| {
        letters
            .next()
            .is_some_and(|letter| !c.is_ascii() || c.eq_ignore_ascii_case(&letter))
    }) && letters.next().is_none()
}

/// The refusal of `sys.dm_db_index_physical_stats` over every database in a mode that scans
/// (decision 30(d), command-categories.md §6.10). It isn't a write, so no flag is offered in any
/// run: the rewrite is what gets past it. `-t` wouldn't do: it stops sqlh's wait, not the I/O and
/// the buffer-pool churn the call has caused by then.
fn wildcard_stats(line: u32, mode: &str) -> Blocked {
    // `SAMPLED` reads a 1% sample of an index, and the whole of one under 10,000 pages (the
    // function's documentation), so "every page" would be false of it.
    let reads = if mode == "SAMPLED" {
        "at least 1% of the pages"
    } else {
        "every page"
    };
    Blocked {
        line,
        reason: format!(
            "sys.dm_db_index_physical_stats(NULL, ..., '{mode}') would read {reads} of every \
             index in every database"
        ),
        advice: "Name the database and object, or use 'LIMITED'".into(),
        lifted_by_write: false,
        instead: None,
    }
}

/// The session state `SET`, at `after`, would leave, if it is one the reset isn't known to clear.
fn set_of_unknown_state(after: &Lexer<'_>) -> Option<&'static str> {
    // A reserved word, so no column: `SET identity_insert = 1` is already the server's syntax
    // error (156 on SQL Server 2016 SP3 and 2025).
    if after.word_is(0, "IDENTITY_INSERT") {
        return Some("SET IDENTITY_INSERT");
    }
    if !after.spells(0, "AUTOPILOT") {
        return None;
    }
    // Not reserved, so `UPDATE #t SET autopilot = 1`, `+=` and `.modify(...)` are a column's. A
    // comma never follows a column there, and the servers take `SET AUTOPILOT, AUTOPILOT ON`;
    // with any other option in the list, or AUTOPILOT not first, they refuse it (1067 or 195).
    match after.kind(1) {
        Some(Kind::Punct(c)) if c != ',' => None,
        _ => Some("SET AUTOPILOT"),
    }
}

/// A refusal of what makes other sessions wait or lose (decision 24, command-categories.md §6.4).
/// `--allow-write` would lift it, but nothing here is a write, so the advice names what to change
/// instead; `mcp` is that advice where it differs, since a call sets no flag.
fn contention(line: u32, reason: String, advice: String, mcp: Option<String>) -> Blocked {
    Blocked {
        line,
        reason,
        advice,
        lifted_by_write: false,
        instead: mcp,
    }
}

/// The digits of an integer literal, as a number; `None` for any other token, or one too big for
/// the servers (error 102).
fn whole_number(token: Option<Token<'_>>) -> Option<i64> {
    token
        .filter(|t| t.kind == Kind::Num && t.text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|t| t.text.parse().ok())
}

/// Where a `SET` names an option that takes a value: what the text gives it.
enum SetValue<'a> {
    /// Nothing the servers take as a value: a column's in an `UPDATE` (`=`, `+=`), or their error,
    /// which sets nothing (`+10`, `(5)`, `-1.0`, `-@n`).
    None,
    Number(i64),
    /// A word, variable or string.
    Other(Token<'a>),
}

/// The value at `after`, just past the option's name. Both servers take a `-` apart from its
/// digits, comments between them included.
fn set_value<'a>(after: &Lexer<'a>) -> SetValue<'a> {
    let Some(first) = after.ahead(0) else {
        return SetValue::None;
    };
    if first.kind == Kind::Punct('-') {
        return whole_number(after.ahead(1)).map_or(SetValue::None, |n| SetValue::Number(-n));
    }
    if let Some(n) = whole_number(Some(first)) {
        return SetValue::Number(n);
    }
    match first.kind {
        Kind::Punct(_) => SetValue::None,
        _ => SetValue::Other(first),
    }
}

/// Moves `at`, just past an option's name in a `SET`, past its value and a comma; false if there
/// is none. Looser than the servers about the value, whose number can have a sign and start with
/// a dot (`- .5`, R119), since a value misread here would hide the options after it. Anything in
/// braces is one: both servers take `{guid '...'}` (R121). What an `UPDATE`'s column has next
/// (`=`, `+=`, `.x(`) is none.
fn at_next_in_set_list(at: &mut Lexer<'_>) -> bool {
    let mut value = false;
    while let Some(t) = at.next() {
        match t.kind {
            Kind::Punct(',') => return value,
            Kind::Punct('-' | '+' | '.') => {}
            Kind::Punct('{') => {
                // A `SET` has a walk of its own, so a batch of open braces is still read once.
                let mut inside = at.by_ref().take_while(|t| !t.is_word("SET"));
                if !inside.any(|t| t.kind == Kind::Punct('}')) {
                    return false;
                }
                value = true;
            }
            Kind::Punct(_) => return false,
            Kind::Num => value = true,
            _ if value => return false,
            _ => value = true,
        }
    }
    false
}

/// The key `OPEN`, at `after`, would leave open, if it opens one. The servers take these bare
/// words only (`OPEN [MASTER] KEY` is a syntax error), and `OPEN [master]` is a cursor's.
fn open_of_key(after: &Lexer<'_>) -> Option<&'static str> {
    // Unlike the word before it, `KEY` is exact on the servers: anything else is error 102.
    if !after.word_is(1, "KEY") {
        return None;
    }
    if after.spells(0, "SYMMETRIC") {
        Some("OPEN SYMMETRIC KEY")
    } else if after.spells(0, "MASTER") {
        Some("OPEN MASTER KEY")
    } else {
        None
    }
}

/// The refusal in `sqlh mcp` of state that could reach the next call on the connection (decision
/// 30(e), command-categories.md §6.3), until a reset test covers it. The CLI's session ends with
/// its run, so the CLI runs these. `advice_for` shows the advice as it is: it names no flag.
fn session_state(line: u32, what: &str) -> Blocked {
    Blocked {
        line,
        reason: format!("{what} leaves session state sqlh mcp's reset isn't known to clear"),
        advice: "Run it with the sqlh CLI, whose session ends with the run".into(),
        lifted_by_write: false,
        instead: None,
    }
}

/// The statement `ADD`, at `after`, starts, if it starts one. These have no `ALTER` or `CREATE` in
/// them, so nothing else sees them (the servers ran each from a statement's place; `SENSITIVITY` is
/// SQL Server 2019's). `TO` is what tells them from a column of `ALTER TABLE #t ADD signature ...`.
fn added_to_a_module_or_column(after: &Lexer<'_>) -> Option<&'static str> {
    if after.spells(0, "SIGNATURE") && after.word_is(1, "TO") {
        Some("ADD SIGNATURE")
    } else if after.spells(0, "COUNTER") && after.spells(1, "SIGNATURE") && after.word_is(2, "TO") {
        Some("ADD COUNTER SIGNATURE")
    } else if after.spells(0, "SENSITIVITY")
        && after.spells(1, "CLASSIFICATION")
        && after.word_is(2, "TO")
    {
        Some("ADD SENSITIVITY CLASSIFICATION")
    } else {
        None
    }
}

/// DBCC commands that only read; those of `DBCC_CHECKED` only in the form `dbcc_form` takes.
/// `MEMORYSTATUS` returns over a hundred small results (119 on SQL Server 2016, 141 on 2025), past
/// `--max-results`' default; the memory views say the same in a few (decision 26(c)).
const DBCC_READ: &[&str] = &[
    "CHECKCONSTRAINTS",
    "CHECKIDENT",
    "INPUTBUFFER",
    "MEMORYSTATUS",
    "OPENTRAN",
    "SHOW_STATISTICS",
    "SQLPERF",
    "TRACESTATUS",
    "USEROPTIONS",
];

/// The DBCC commands of `DBCC_READ` whose arguments decide whether they only read, each with the
/// form that does, as a refusal shows it (decision 26(a), command-categories.md §6.1).
const DBCC_CHECKED: &[(&str, &str)] = &[
    (
        "CHECKCONSTRAINTS",
        "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
    ),
    ("CHECKIDENT", "DBCC CHECKIDENT (N'<table>', NORESEED)"),
    ("SQLPERF", "DBCC SQLPERF(LOGSPACE)"),
];

/// Why a DBCC command of `DBCC_CHECKED` in another form doesn't only read, for its refusal.
fn dbcc_otherwise(command: &str) -> &'static str {
    match command {
        "CHECKCONSTRAINTS" => {
            "without a table or constraint checks every constraint of every table in the database"
        }
        "CHECKIDENT" => "without NORESEED can reseed the table's identity",
        _ => {
            "is taken only as LOGSPACE: with a statistics name and CLEAR it resets server statistics"
        }
    }
}

/// Whether a DBCC command of `DBCC_CHECKED` (`command`, upper case) is in the form that only reads;
/// `args` is just past the command's word. Only the literal form passes, and what follows it is
/// read by the main loop as any statement is.
fn dbcc_form(command: &str, args: &Lexer<'_>) -> bool {
    let mut at = args.clone();
    if at.next().is_none_or(|t| t.kind != Kind::Punct('(')) {
        return false;
    }
    let shaped = match command {
        "SQLPERF" => at
            .next()
            .is_some_and(|t| t.is_word("LOGSPACE") || is_string(&t, "LOGSPACE")),
        "CHECKIDENT" => {
            object_named(&mut at)
                && at.next().is_some_and(|t| t.kind == Kind::Punct(','))
                && at.next().is_some_and(|t| t.is_word("NORESEED"))
        }
        // Its options (ALL_CONSTRAINTS, ALL_ERRORMSGS, NO_INFOMSGS) only change what it reports.
        "CHECKCONSTRAINTS" => return object_named(&mut at) && at.kind(0) == Some(Kind::Punct(')')),
        _ => false,
    };
    if !shaped || at.next().is_none_or(|t| t.kind != Kind::Punct(')')) {
        return false;
    }
    // SQLPERF and CHECKIDENT take NO_INFOMSGS and no other option.
    if at.word_is(0, "WITH") {
        if !at.word_is(1, "NO_INFOMSGS") {
            return false;
        }
        at = at.after(2);
    }
    ends_a_statement(&at)
}

/// Whether the argument at `at` names one object: a nonblank string literal, or a name of
/// one or more parts that is no reserved word, not a variable (whose value could be blank). It
/// moves `at` past it.
fn object_named(at: &mut Lexer<'_>) -> bool {
    let Some(first) = at.ahead(0) else {
        return false;
    };
    if first.kind == Kind::Str {
        at.next();
        return string_value(&first).is_some_and(|(value, _)| !value.trim().is_empty());
    }
    let mut parts = Dotted::new(at);
    let mut named = false;
    for t in parts.by_ref() {
        match t.kind {
            Kind::Punct('.') => {}
            Kind::Word if !is_reserved(t.name) && !in_list(&["NULL", "DEFAULT"], t.name) => {
                named = true;
            }
            // An empty or blank quoted name names nothing, and `""` is a string under
            // QUOTED_IDENTIFIER OFF, where a backslash at a line's end joins its lines (R92).
            Kind::Quoted
                if t.name.trim().is_empty()
                    || string_value(&t).is_some_and(|(value, _)| value.trim().is_empty()) =>
            {
                return false;
            }
            Kind::Quoted | Kind::Temp => named = true,
            _ => return false,
        }
    }
    *at = parts.rest();
    named
}

/// Whether a backup's path names a file on the server's own disks (command-categories.md §6.2,
/// local literal). Windows takes `\` and `/` alike, so two of them first name a share, `\\?\` and
/// `\\.\` included; `\??\` is the NT namespace, where a share is `\??\UNC\`; `://` is a URL. What
/// the path starts with is read past spaces and control characters of any kind, which can only
/// refuse more.
fn is_local_path(path: &str) -> bool {
    let path = path_start(path);
    let separator = |c: char| c == '\\' || c == '/';
    let mut start = path.chars();
    let first = start.next();
    let second = start.next();
    let shared = first.is_some_and(separator) && second.is_some_and(separator);
    let nt_namespace = first.is_some_and(separator)
        && second == Some('?')
        && start.next() == Some('?')
        && start.next().is_some_and(separator);
    !shared && !nt_namespace && !path.contains("://")
}

/// A path's start as the guard reads it: past spaces and control characters of any kind. Windows
/// keeps a leading space (R97), so this is the guard's policy, not Windows' reading: skipping
/// them can only refuse more.
fn path_start(path: &str) -> &str {
    path.trim_start_matches(|c: char| c.is_whitespace() || c.is_control())
}

/// Whether a path starts with a Windows namespace prefix, `\\?\`, `\\.\` or `\??\` (either
/// separator), which `is_local_path` refuses: such a path can lead to a share or a device as well
/// as a local file, so its refusal can't say which (R93). `\\?` and `\\.` alone are the root
/// Windows makes of them (R97).
fn in_namespace(path: &str) -> bool {
    let separator = |c: char| c == '\\' || c == '/';
    let mut start = path_start(path).chars();
    let (a, b, c, d) = (start.next(), start.next(), start.next(), start.next());
    let win32 = b.is_some_and(separator) && matches!(c, Some('?' | '.')) && d.is_none_or(separator);
    let nt = b == Some('?') && c == Some('?') && d.is_some_and(separator);
    a.is_some_and(separator) && (win32 || nt)
}

/// The Windows device a backup's path names, if its last part is one (R85): `CON`, `PRN`,
/// `AUX`, `NUL`, `COM0`–`COM9` and `LPT0`–`LPT9` (with `¹`, `²`, `³` too), `CONIN$` and
/// `CONOUT$`, in any case, whatever follows a `.` or `:` and with trailing spaces and dots, which
/// Windows ignores. A device is no backup file, and reading one can wait without end.
fn device_named(path: &str) -> Option<&str> {
    let path = match path.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => &path[2..],
        _ => path,
    };
    let last = path.rsplit(['\\', '/']).next().unwrap_or(path);
    let base = last
        .split(['.', ':'])
        .next()
        .unwrap_or(last)
        .trim_end_matches([' ', '.']);
    let upper = base.to_ascii_uppercase();
    let numbered = |prefix: &str| {
        upper.strip_prefix(prefix).is_some_and(|n| {
            matches!(n, "¹" | "²" | "³") || (n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
        })
    };
    let device = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT");
    device.then_some(base)
}

/// Whether nothing at `at` continues the statement before it: the input's end, a `;`, or a word
/// that starts the next statement (`WITH` excepted, which would be read as the statement's options).
fn ends_a_statement(at: &Lexer<'_>) -> bool {
    match at.ahead(0) {
        None => true,
        Some(t) => {
            t.kind == Kind::Punct(';')
                || (t.kind == Kind::Word && in_list(STATEMENT_START, t.name) && !t.is_word("WITH"))
        }
    }
}

/// What to read in place of a DBCC command not in `DBCC_READ` (command-categories.md §6.9). The
/// guard runs before connecting, so it can't ask the server's version, and the refusal states
/// what the reader may not have or may not find in the docs. Each was run on SQL Server 2016 SP3
/// and 2025, except `sys.dm_db_page_info`, which 2016 lacks (decision 49).
const DBCC_INSTEAD: &[(&str, &str)] = &[
    ("DBINFO", "DATABASEPROPERTYEX(name, 'LastGoodCheckDbTime')"),
    ("IND", "sys.dm_db_database_page_allocations (undocumented)"),
    ("LOGINFO", "sys.dm_db_log_info"),
    ("PAGE", "sys.dm_db_page_info (SQL Server 2019 and later)"),
    ("PROCCACHE", "sys.dm_exec_cached_plans"),
    ("SHOWCONTIG", "sys.dm_db_index_physical_stats"),
    ("SHOWFILESTATS", "sys.dm_db_file_space_usage"),
];

/// The statements `ALTER` and `CREATE` make, for a refusal to name one (decision 23). An entry
/// that begins another comes after it, as the first match is the one named. Only these are
/// ever shown, never the input's words, so what follows `ALTER` can't turn up as a statement.
const DDL_STATEMENTS: &[&str] = &[
    "AGGREGATE",
    "APPLICATION ROLE",
    "ASSEMBLY",
    "ASYMMETRIC KEY",
    "AUTHORIZATION",
    "AVAILABILITY GROUP",
    "BROKER PRIORITY",
    "CERTIFICATE",
    "COLUMN ENCRYPTION KEY",
    "COLUMN MASTER KEY",
    "COLUMNSTORE INDEX",
    "CONTRACT",
    "CREDENTIAL",
    "CRYPTOGRAPHIC PROVIDER",
    "DATABASE AUDIT SPECIFICATION",
    "DATABASE ENCRYPTION KEY",
    "DATABASE SCOPED CONFIGURATION",
    "DATABASE SCOPED CREDENTIAL",
    "DATABASE",
    "DEFAULT",
    "ENDPOINT",
    "EVENT NOTIFICATION",
    "EVENT SESSION",
    "EXTERNAL DATA SOURCE",
    "EXTERNAL FILE FORMAT",
    "EXTERNAL LANGUAGE",
    "EXTERNAL LIBRARY",
    "EXTERNAL RESOURCE POOL",
    "EXTERNAL TABLE",
    "FULLTEXT CATALOG",
    "FULLTEXT INDEX",
    "FULLTEXT STOPLIST",
    "FUNCTION",
    "INDEX",
    "LOGIN",
    "MASTER KEY",
    "MESSAGE TYPE",
    "PARTITION FUNCTION",
    "PARTITION SCHEME",
    "PRIMARY XML INDEX",
    "PROC",
    "PROCEDURE",
    "QUEUE",
    "REMOTE SERVICE BINDING",
    "RESOURCE GOVERNOR",
    "RESOURCE POOL",
    "ROLE",
    "ROUTE",
    "RULE",
    "SCHEMA",
    "SEARCH PROPERTY LIST",
    "SECURITY POLICY",
    "SELECTIVE XML INDEX",
    "SEQUENCE",
    "SERVER AUDIT SPECIFICATION",
    "SERVER AUDIT",
    "SERVER CONFIGURATION",
    "SERVER ROLE",
    "SERVICE MASTER KEY",
    "SERVICE",
    "SPATIAL INDEX",
    "STATISTICS",
    "SYMMETRIC KEY",
    "SYNONYM",
    "TRIGGER",
    "TYPE",
    "USER",
    "VIEW",
    "WORKLOAD CLASSIFIER",
    "WORKLOAD GROUP",
    "XML INDEX",
    "XML SCHEMA COLLECTION",
];

/// The most words an entry of `DDL_STATEMENTS` has.
const DDL_WORDS: usize = 3;

/// `verb` and the statement of `DDL_STATEMENTS` the input names at `after`, or `verb` alone. It
/// reads a few tokens once, and only on the way to a refusal, which ends the pass.
fn ddl_statement(verb: &str, after: &Lexer<'_>) -> String {
    let mut lex = after.clone();
    let written: [&str; DDL_WORDS] = std::array::from_fn(|_| {
        lex.next()
            .filter(|t| t.kind == Kind::Word)
            .map_or("", |t| t.name)
    });
    let statement = DDL_STATEMENTS.iter().find(|statement| {
        statement
            .split(' ')
            .zip(written)
            .all(|(word, seen)| word.eq_ignore_ascii_case(seen))
    });
    match statement {
        Some(statement) => format!("{verb} {statement}"),
        None => verb.to_owned(),
    }
}

/// Words that can start a statement. A batch that starts with any other word is an
/// implicit procedure call (`sp_who2` alone runs the procedure).
const STATEMENT_START: &[&str] = &[
    "ADD",
    "ALTER",
    "BACKUP",
    "BEGIN",
    "BREAK",
    "BULK",
    "CHECKPOINT",
    "CLOSE",
    "COMMIT",
    "CONTINUE",
    "CREATE",
    "DBCC",
    "DEALLOCATE",
    "DECLARE",
    "DELETE",
    "DENY",
    "DISABLE",
    "DROP",
    "ELSE",
    "ENABLE",
    "END",
    "EXEC",
    "EXECUTE",
    "FETCH",
    "GET",
    "GOTO",
    "GRANT",
    "IF",
    "INSERT",
    "KILL",
    "LINENO",
    "MERGE",
    "MOVE",
    "OPEN",
    "PRINT",
    "RAISERROR",
    "READTEXT",
    "RECEIVE",
    "RECONFIGURE",
    "RESTORE",
    "RETURN",
    "REVERT",
    "REVOKE",
    "ROLLBACK",
    "SAVE",
    "SELECT",
    "SEND",
    "SET",
    "SETUSER",
    "SHUTDOWN",
    "THROW",
    "TRUNCATE",
    "UPDATE",
    "UPDATETEXT",
    "USE",
    "WAITFOR",
    "WHILE",
    "WITH",
    "WRITETEXT",
];

/// The classifier's work budget (DESIGN.md §7, plan-history.md R18), the backstop under the linear
/// scans below. Every token the classifier reads costs one unit, lookahead included, so
/// reading the same suffix again is paid for again; a read also costs one unit for each 32
/// bytes it went over, so a huge string or comment that a lookahead crosses over and over is
/// not free. Each pass over a batch (the write classifier, and `--check`'s NOEXEC search) gets
/// `WORK_BASE` plus `WORK_PER_BYTE` for each byte of the text. A plain pass costs at most 1
/// unit a byte (a token of one byte) and the costliest input found, a `DROP TABLE #,#,...` list,
/// 2.5, so no ordinary input comes near it: it is there for the shape nobody thought of. For
/// the largest batch it is 32 million units, which took 0.4 s at the fastest rate measured
/// (75 million units a second) and 1 s at the slowest (31 million): DESIGN.md §11,
/// notes/memory.md. A comparison by collation walks what a read has already been charged for, at
/// most `NAME_MAX_BYTES` of it.
const WORK_BASE: u64 = 2_000_000;
const WORK_PER_BYTE: u64 = 3;

/// How many `TOP ( ... )` clauses of INSERT, UPDATE and DELETE may be open at once. The
/// classifier remembers each one until its `)` shows what the statement writes to, which is
/// how it reads the input once however deeply they nest. A real statement nests a few.
const MAX_OPEN_TOP: usize = 16_384;

/// How many parentheses (opening and closing) the arguments of a procedure in `ARG_CHECKS`,
/// which takes none, may have.
const MAX_ARG_PARENS: usize = 8;

/// How many times the second to the fourth arguments of `PHYSICAL_STATS` may call it, or a name
/// that spells it. Nothing real does this at all; the limit is what keeps `read_stats_call` linear.
const MAX_STATS_NAMED: usize = 8;

/// How much work a batch's classification has done, shared by every `Lexer` copy made for it.
struct Work {
    used: Cell<u64>,
    limit: u64,
    /// The line the work ran out on.
    line: Cell<u32>,
}

impl Work {
    /// The budget of one pass over `sql`: `base` plus `per_byte` for each byte.
    fn new(sql: &str, base: u64, per_byte: u64) -> Self {
        Work {
            used: Cell::new(0),
            limit: base.saturating_add(per_byte.saturating_mul(sql.len() as u64)),
            line: Cell::new(1),
        }
    }

    fn exceeded(&self) -> bool {
        self.used.get() > self.limit
    }

    /// Pays `units` for a read that ended on `line`.
    fn charge(&self, units: u64, line: u32) {
        let before = self.used.get();
        self.used.set(before.saturating_add(units));
        if before <= self.limit && self.exceeded() {
            self.line.set(line);
        }
    }

    /// The refusal for a batch whose classification used more than its budget.
    fn refusal(&self) -> Blocked {
        too_complex(
            self.line.get(),
            &format!(
                "it would take more than {} token reads to classify, which is the most one \
                 batch of this size is given",
                self.limit
            ),
        )
    }
}

/// The refusal for input the read-only check can't classify in bounded work. `--allow-write`
/// skips the classifier, so it lifts this one, as it does the others.
fn too_complex(line: u32, why: &str) -> Blocked {
    Blocked::write_or(
        line,
        format!("this input is too complex for the read-only check: {why}"),
        "Simplify it or split it into smaller batches with GO".into(),
        " if the write is intended",
    )
}

pub fn check(sql: &str, policy: Policy) -> Result<(), Blocked> {
    check_within(sql, policy, WORK_BASE, WORK_PER_BYTE)
}

/// Whether `sql`, a run's one batch, is a read that a transaction breaks, which then runs alone
/// and without the wrapper (decision 26(d) as amended by decision 106, command-categories.md
/// §6.2): exactly `KILL <session id> WITH STATUSONLY`, comments and one `;` allowed. Inside a
/// transaction it is the servers' error 6115; alone it reports a rollback's progress and ends
/// nothing (6120 when none is in progress), with `ALTER ANY CONNECTION` (§10 item 2). Nothing
/// else runs with it, so nothing else needs the wrapper. Read in full only when it starts with
/// `KILL`, so it costs a few tokens.
pub fn runs_alone(sql: &str) -> bool {
    let mut lex = Lexer::new(sql);
    let mut next = || lex.next();
    next().is_some_and(|t| t.is_word("KILL"))
        && next().is_some_and(|t| {
            t.kind == Kind::Num && !t.text.is_empty() && t.text.bytes().all(|b| b.is_ascii_digit())
        })
        && next().is_some_and(|t| t.is_word("WITH"))
        && next().is_some_and(|t| t.is_word("STATUSONLY"))
        && match next() {
            None => true,
            Some(t) => t.kind == Kind::Punct(';') && next().is_none(),
        }
}

/// `check` with the work budget of each pass spelled out, so that tests can spend one.
fn check_within(sql: &str, policy: Policy, base: u64, per_byte: u64) -> Result<(), Blocked> {
    if policy.is_open() {
        return Ok(());
    }
    if policy.compile_only {
        metered(sql, policy, base, per_byte, |guard| {
            guard.check_compile_only()
        })?;
    }
    if !policy.writes {
        metered(sql, policy, base, per_byte, |guard| guard.check_writes())?;
    }
    Ok(())
}

/// Runs one pass of the classifier over `sql` with a budget of its own. Once the budget is
/// spent every lexer reports the end of the input, so whatever the pass made of that is not an
/// answer: it is replaced by the refusal. A refusal found before then has not spent the
/// budget, and stands.
fn metered(
    sql: &str,
    policy: Policy,
    base: u64,
    per_byte: u64,
    pass: impl FnOnce(&Guard<'_>) -> Result<(), Blocked>,
) -> Result<(), Blocked> {
    let work = Work::new(sql, base, per_byte);
    let result = pass(&Guard {
        sql,
        work: &work,
        compile_only: policy.compile_only,
        reused_session: policy.reused_session,
        lock_timeout: policy.lock_timeout,
        snapshot: policy.snapshot,
    });
    if work.exceeded() {
        return Err(work.refusal());
    }
    result
}

/// Whether `sql` has the bare word `XACT_ABORT` among its tokens, which is how `SET XACT_ABORT`
/// is written (a comment, a string or a `[bracketed]` name is not one). Not a guard check: a
/// run whose input says it counts rows exactly (DESIGN.md §4.4), because with XACT_ABORT ON an
/// attention rolls the transaction back, and a counting that stopped early would end with the
/// wrapper transaction gone. Dynamic SQL in a string is not seen; that run is cut like any
/// other. One pass over the text, so it needs no budget.
pub fn mentions_xact_abort(sql: &str) -> bool {
    Lexer::new(sql).any(|t| t.spells_word("XACT_ABORT"))
}

/// The words of `STATEMENT_START` whose statements return nothing a reader would miss: no rows,
/// no messages. A stopped count that cancels one of them loses nothing it would show.
const SILENT_STARTS: &[&str] = &[
    "ADD",
    "BEGIN",
    "BREAK",
    "CLOSE",
    "COMMIT",
    "CONTINUE",
    "DEALLOCATE",
    "DECLARE",
    "ELSE",
    "END",
    "IF",
    "LINENO",
    "OPEN",
    "RETURN",
    "REVERT",
    "ROLLBACK",
    "SAVE",
    "SET",
    "USE",
];

/// The words that make output come several times: a procedure's results, a loop's (`WHILE`,
/// `GOTO`), which repeats the statements in it, and a `DBCC` command's (`SHOW_STATISTICS`
/// returns its header, density vector and histogram as three results; R48). Each counts as
/// two.
const REPEATING_STARTS: &[&str] = &["DBCC", "EXEC", "EXECUTE", "GOTO", "WHILE"];

/// Whether `token`, after a `SET`, names a session option that adds output to the statements
/// after it: `STATISTICS` (`PROFILE` and `XML` add a result after each query's own, `IO` and
/// `TIME` messages) or a `SHOWPLAN_` option, whose plans come in place of each statement's
/// results (R48). `OFF` matches as well as `ON`: erring toward more output is the safe way.
fn adds_output(token: Token<'_>) -> bool {
    token.is_word("STATISTICS")
        || (token.kind == Kind::Word
            && token
                .name
                .get(..9)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("SHOWPLAN_")))
        || ["SHOWPLAN_ALL", "SHOWPLAN_TEXT", "SHOWPLAN_XML"]
            .iter()
            .any(|option| token.spells_word(option))
}

/// Whether `sql` sets a session option that adds output (`adds_output`, R48): it lasts for the
/// rest of the session, so the batches after this one can show more than their statements say,
/// and a stopped count in any of them could cancel it (`run::run_opened`). One pass over the
/// text, like `mentions_xact_abort`.
pub fn sets_output_modes(sql: &str) -> bool {
    let mut lex = Lexer::new(sql);
    while let Some(token) = lex.next() {
        if token.is_word("SET") && lex.ahead(0).is_some_and(adds_output) {
            return true;
        }
    }
    false
}

/// Whether more than one of the statements in `sql` can return rows or messages (decision 45,
/// DESIGN.md §4.4). A stopped count of hidden rows cancels the rest of its batch, so a batch
/// with one such statement loses nothing to it, and one with more gets the longer count
/// (`db::LATER_STATEMENTS_BUDGET`) so its later statements still run.
///
/// It errs toward yes, never toward no: a wrong yes costs a few seconds of counting, a wrong no
/// would cancel statements unseen. At parenthesis depth 0 it counts each word that starts a
/// statement, except the `SILENT_STARTS`; one of the `REPEATING_STARTS`, a `SET` of an option
/// that adds output (`adds_output`, R48), or a batch that is an implicit procedure call, counts
/// as two, since a procedure can return several results, a loop repeats its statements' output,
/// and such an option adds output to the statements after it (an earlier batch's is
/// `sets_output_modes`). Two words continue a
/// statement and aren't counted: the query after a common table expression (`WITH c AS (...)
/// SELECT`), and a `SELECT` after `UNION`, `EXCEPT` or `INTERSECT` (and `ALL`). A `WITH` starts
/// a common table expression only at the start of the batch or after `;`, `BEGIN` or `ELSE`,
/// as T-SQL requires; elsewhere it is a table hint, `ROLLUP`, `TIES` and the like. One pass
/// over the text, like `mentions_xact_abort`, so it needs no budget.
pub fn several_outputs(sql: &str) -> bool {
    let start = Lexer::new(sql);
    let mut outputs = if starts_an_implicit_call(&start) {
        2
    } else {
        0
    };
    let mut depth = 0usize;
    // Where a `WITH` may start a common table expression: the batch's start, or after `;`,
    // `BEGIN` or `ELSE`.
    let mut statement_boundary = true;
    let mut cte_query_next = false;
    let mut set_operand_next = false;
    let mut lex = start;
    while let Some(token) = lex.next() {
        let boundary = statement_boundary;
        statement_boundary = false;
        match token.kind {
            Kind::Punct('(') => {
                // A query in parentheses where a statement starts: `(SELECT 1) UNION ...`.
                if boundary && depth == 0 {
                    outputs += 1;
                }
                depth += 1;
                set_operand_next = false;
            }
            Kind::Punct(')') => depth = depth.saturating_sub(1),
            Kind::Punct(';') => statement_boundary = depth == 0,
            Kind::Word if depth == 0 => {
                if token.is_word("BEGIN") || token.is_word("ELSE") {
                    statement_boundary = true;
                }
                if token.is_word("UNION") || token.is_word("EXCEPT") || token.is_word("INTERSECT") {
                    set_operand_next = true;
                    continue;
                }
                if token.is_word("ALL") && set_operand_next {
                    continue;
                }
                // A word the servers don't reserve counts however it is spelled: this errs toward
                // yes.
                let mut buf = [0; KEYWORD_MAX];
                let name = if token.name.is_ascii() {
                    token.name
                } else {
                    keyword(token.name, &mut buf)
                };
                let continues = (set_operand_next && token.is_word("SELECT"))
                    || (cte_query_next
                        && in_list(&["SELECT", "INSERT", "UPDATE", "DELETE", "MERGE"], name));
                set_operand_next = false;
                if continues {
                    cte_query_next = false;
                    continue;
                }
                if token.is_word("WITH") {
                    if boundary {
                        cte_query_next = true;
                        outputs += 1;
                    }
                } else if in_list(REPEATING_STARTS, name)
                    || (token.is_word("SET") && lex.ahead(0).is_some_and(adds_output))
                {
                    outputs += 2;
                } else if in_list(STATEMENT_START, name)
                    && !in_list(SILENT_STARTS, name)
                    && !(name.eq_ignore_ascii_case("MERGE") && is_merge_hint(&lex))
                {
                    outputs += 1;
                }
            }
            _ => set_operand_next = false,
        }
        if outputs >= 2 {
            return true;
        }
    }
    false
}

/// What in a batch's text asks to read uncommitted data (`uncommitted_reads`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UncommittedReads {
    /// A table hint `NOLOCK`.
    pub nolock: bool,
    /// A table hint `READUNCOMMITTED`.
    pub readuncommitted: bool,
    /// `SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED`.
    pub isolation: bool,
}

impl UncommittedReads {
    pub fn add(&mut self, other: UncommittedReads) {
        self.nolock |= other.nolock;
        self.readuncommitted |= other.readuncommitted;
        self.isolation |= other.isolation;
    }

    /// Records the hint `name` spells, if it does (`[NOLOCK ]`, as the server reads it).
    fn hint(&mut self, name: &str) {
        if spells(name, "NOLOCK") {
            self.nolock = true;
        } else if spells(name, "READUNCOMMITTED") {
            self.readuncommitted = true;
        }
    }
}

/// The table hints, for what may follow `NOLOCK` in a `WITH (...)` written with spaces
/// (`WITH (NOLOCK INDEX(1))`, deprecated but accepted). A column of `OPENJSON(...) WITH (nolock
/// int)` is followed by its type instead.
const TABLE_HINTS: &[&str] = &[
    "FORCESCAN",
    "FORCESEEK",
    "HOLDLOCK",
    "IGNORE_CONSTRAINTS",
    "IGNORE_TRIGGERS",
    "INDEX",
    "KEEPDEFAULTS",
    "KEEPIDENTITY",
    "NOEXPAND",
    "NOLOCK",
    "NOWAIT",
    "PAGLOCK",
    "READCOMMITTED",
    "READCOMMITTEDLOCK",
    "READPAST",
    "READUNCOMMITTED",
    "REPEATABLEREAD",
    "ROWLOCK",
    "SERIALIZABLE",
    "SNAPSHOT",
    "SPATIAL_WINDOW_MAX_CELLS",
    "TABLOCK",
    "TABLOCKX",
    "UPDLOCK",
    "XLOCK",
];

/// Reserved words that can follow a table's name, so none of them is its alias. `FROM t WHERE
/// (nolock) = 1` has no hint, nor has any statement that follows the table (`STATEMENT_START`).
const NOT_AN_ALIAS: &[&str] = &[
    "AND",
    "BY",
    "CASE",
    "CROSS",
    "EXCEPT",
    "FOR",
    "FULL",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INNER",
    "INTERSECT",
    "INTO",
    "IS",
    "LEFT",
    "LIKE",
    "NOT",
    "ON",
    "OPTION",
    "OR",
    "ORDER",
    "OUTER",
    "OUTPUT",
    "OVER",
    "PIVOT",
    "RIGHT",
    "TABLESAMPLE",
    "UNION",
    "UNPIVOT",
    "VALUES",
    "WHERE",
];

fn is_reserved(name: &str) -> bool {
    in_list(STATEMENT_START, name) || in_list(NOT_AN_ALIAS, name)
}

/// Whether a bare word can be a table's name. `is_reserved` holds a few words that T-SQL doesn't
/// reserve: both servers read `FROM OUTPUT ([XLOCK])` as a table and its hint.
fn can_name_a_table(word: &str) -> bool {
    !is_reserved(word) || in_list(UNRESERVED_STARTS, word) || word.eq_ignore_ascii_case("OUTPUT")
}

/// Where the scan of `uncommitted_reads` stands in naming a table. Only a table's name or alias
/// can take a hint without `WITH`, and `name (x)` means something else everywhere else.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TableSource {
    Off,
    /// Past `FROM`, `JOIN`, `USING`, or a comma between tables: a table's name comes next.
    Expected,
    Name,
    Dot,
    As,
    Alias,
    /// Past what can take a bare hint (a parenthesis, a `WITH`, a table variable): an alias may
    /// still come, and a comma still leads to the next table.
    Past,
}

impl TableSource {
    /// The state after `token` at the parenthesis depth of the table list, which isn't a
    /// parenthesis or a word that starts a list.
    fn after(self, token: Token<'_>) -> TableSource {
        use TableSource::*;
        match (self, token.kind) {
            (Off, _) => Off,
            // `tempdb..#t` and `dbo.#t` name the session's table too.
            (Dot, Kind::Word | Kind::Quoted | Kind::Temp) => Name,
            (Expected, Kind::Word) if is_reserved(token.name) => Off,
            (Expected, Kind::Word | Kind::Quoted | Kind::Temp) => Name,
            // `FROM @t (NOLOCK)` is a syntax error (1018), so it never reads.
            (Expected, Kind::Var) => Past,
            (Name, Kind::Word) if token.is_word("AS") => As,
            (Name, Kind::Word) if is_reserved(token.name) => Off,
            // An alias may be spelled like a temp table: `FROM t AS #a (NOLOCK)` reads.
            (Name | As, Kind::Word | Kind::Quoted | Kind::Temp) => Alias,
            (Past, Kind::Word) if !token.is_word("AS") && is_reserved(token.name) => Off,
            (Past, Kind::Word | Kind::Quoted | Kind::Temp) => Past,
            // `FROM .sys.objects` and `FROM ..t` name a table too.
            (Name | Dot | Expected, Kind::Punct('.')) => Dot,
            (Name | Alias | Past, Kind::Punct(',')) => Expected,
            _ => Off,
        }
    }
}

/// Whether a batch is the definition of a module: `CREATE [OR ALTER]` or `ALTER` of one. Such a
/// statement must start its batch, and it stores its text without running it.
fn defines_a_module(start: &Lexer<'_>) -> bool {
    let modules = ["FUNCTION", "PROC", "PROCEDURE", "TRIGGER", "VIEW"];
    let is_module = |n| start.word(n).is_some_and(|w| in_list(&modules, w));
    if start.word_is(0, "ALTER") {
        is_module(1)
    } else if start.word_is(0, "CREATE") {
        is_module(1) || (start.word_is(1, "OR") && start.word_is(2, "ALTER") && is_module(3))
    } else {
        false
    }
}

/// The one of `LOCK_HINTS` that `name` spells, as the servers compare hints.
fn lock_hint(name: &str) -> Option<&'static str> {
    LOCK_HINTS.iter().find(|hint| spells(name, hint)).copied()
}

/// What in `sql` asks to read uncommitted data, for the run's note (decision 30(a), DESIGN.md
/// §4.3). Not a guard check: nothing is refused, and it runs with writes allowed too, where the
/// classifier doesn't.
///
/// A false note says rows may be dirty that aren't, so a word counts only where the server takes
/// it as a hint, as checked on SQL Server 2016 and 2025:
/// - `WITH (...)`, a word of that list at its own depth. `INDEX = nolock` names an index, and an
///   `OPENJSON` column is followed by its type.
/// - `t (NOLOCK)` or `t a (NOLOCK)` with nothing else in the parentheses, the only form the
///   server takes without `WITH`, after `FROM`, `JOIN`, `USING` or a comma that follows such a
///   table. `t nolock` is an alias, and reads committed. After `APPLY`, `f(nolock)` is more often
///   a function given a column, so that form isn't looked for there.
/// - `SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED` (or `TRAN`).
///
/// A `FROM` that is part of an expression starts no table list: `TRIM(x FROM y)` and `a IS
/// DISTINCT FROM b`.
///
/// The text is all it has: `FROM f(nolock)` with a column of an outer query as the argument
/// counts, a table list that goes on past a derived table or an `ON` doesn't, and neither does
/// dynamic SQL or a module's own hints. One pass over the text, with lookahead of a few tokens
/// and only on rare tokens, like `several_outputs`, so it needs no budget.
pub fn uncommitted_reads(sql: &str) -> UncommittedReads {
    let mut found = UncommittedReads::default();
    let mut lex = Lexer::new(sql);
    if defines_a_module(&lex) {
        return found;
    }
    let mut depth = 0usize;
    let mut source = TableSource::Off;
    let mut source_depth = 0usize;
    // The depth inside the `WITH (` being read.
    let mut hints: Option<usize> = None;
    let mut after_with = false;
    let mut after_equals = false;
    let mut after_trim = false;
    let mut after_distinct = false;
    // A bit per depth, set when the parenthesis that opened that depth is a `TRIM(`. From 64 deep
    // a `TRIM(x FROM y)` reads as a table list, which at worst says too much (DESIGN.md §4.3).
    let mut trims = 0u64;
    let depth_bit = |depth: usize| 1u64.checked_shl(depth as u32).unwrap_or(0);
    while let Some(token) = lex.next() {
        let with = std::mem::take(&mut after_with);
        let trim = std::mem::take(&mut after_trim);
        let distinct = std::mem::take(&mut after_distinct);
        let equals = std::mem::replace(&mut after_equals, token.kind == Kind::Punct('='));
        let in_table_list = depth == source_depth;
        match token.kind {
            Kind::Punct('(') => {
                depth += 1;
                if trim {
                    trims |= depth_bit(depth);
                } else {
                    trims &= !depth_bit(depth);
                }
                if with && hints.is_none() {
                    hints = Some(depth);
                }
                if !in_table_list {
                    continue;
                }
                match source {
                    TableSource::Expected => source_depth = depth,
                    TableSource::Name | TableSource::Alias => {
                        if let Some(hint) = lex.ahead(0)
                            && matches!(hint.kind, Kind::Word | Kind::Quoted)
                            && lex.kind(1) == Some(Kind::Punct(')'))
                        {
                            found.hint(hint.name);
                        }
                        source = TableSource::Past;
                    }
                    TableSource::Past if with => {}
                    _ => source = TableSource::Off,
                }
            }
            Kind::Punct(')') => {
                if hints == Some(depth) {
                    hints = None;
                }
                if in_table_list {
                    source = TableSource::Off;
                }
                depth = depth.saturating_sub(1);
            }
            Kind::Word => {
                let mut buf = [0; KEYWORD_MAX];
                match keyword(token.name, &mut buf) {
                    "FROM" if distinct || trims & depth_bit(depth) != 0 => {}
                    "FROM" | "JOIN" | "USING" => {
                        source = TableSource::Expected;
                        source_depth = depth;
                        continue;
                    }
                    "TRIM" => after_trim = true,
                    "DISTINCT" => after_distinct = true,
                    "WITH" => {
                        after_with = true;
                        if in_table_list {
                            source = match source {
                                TableSource::Name | TableSource::Alias | TableSource::Past => {
                                    TableSource::Past
                                }
                                _ => TableSource::Off,
                            };
                        }
                        continue;
                    }
                    "NOLOCK" | "READUNCOMMITTED"
                        if hints == Some(depth)
                            && !equals
                            && lex.ahead(0).is_some_and(|next| {
                                matches!(next.kind, Kind::Punct(',' | ')'))
                                    || TABLE_HINTS.iter().any(|hint| next.spells_word(hint))
                            }) =>
                    {
                        found.hint(token.name);
                    }
                    "SET"
                        if lex
                            .word(0)
                            .is_some_and(|w| in_list(&["TRAN", "TRANSACTION"], w))
                            && lex.spells(1, "ISOLATION")
                            && lex.spells(2, "LEVEL")
                            && lex.word_is(3, "READ")
                            && lex.spells(4, "UNCOMMITTED") =>
                    {
                        found.isolation = true;
                    }
                    _ => {}
                }
                if in_table_list {
                    source = source.after(token);
                }
            }
            _ => {
                if in_table_list {
                    source = source.after(token);
                }
            }
        }
    }
    found
}

/// Whether a batch whose text starts at `start` is a procedure call to the servers, by what comes
/// first: a name that is no statement's keyword, a temp procedure's (`##p 1`), or one with leading
/// dots (`.p`, `...p`). Other first tokens are their syntax error, or need a declaration that can't
/// come first (`@p 1` is error 137).
fn starts_an_implicit_call(start: &Lexer<'_>) -> bool {
    let Some(first) = start.ahead(0) else {
        return false;
    };
    let is_label = || start.kind(1) == Some(Kind::Punct(':'));
    match first.kind {
        Kind::Word => !in_list(STATEMENT_START, first.name) && !is_label(),
        Kind::Temp => !is_label(),
        Kind::Quoted | Kind::Punct('.') => true,
        _ => false,
    }
}

/// The classifier reads the batch as a stream of tokens and keeps none of them: where it
/// needs to look ahead it reads on from a copy of its position (a `Lexer`). What it holds
/// therefore doesn't depend on how many tokens the input has (plan-history.md 2.14), but for the
/// open `TOP ( ... )` clauses (at most `MAX_OPEN_TOP`, a few bytes each). Every read is paid for
/// out of `work`.
struct Guard<'a> {
    sql: &'a str,
    work: &'a Work,
    /// `Policy::compile_only`.
    compile_only: bool,
    /// `Policy::reused_session`.
    reused_session: bool,
    /// `Policy::lock_timeout`.
    lock_timeout: u32,
    /// `Policy::snapshot`.
    snapshot: bool,
}

#[derive(Clone, Copy, Debug)]
enum Write {
    Insert,
    Update,
    Delete,
}

/// An INSERT, UPDATE or DELETE whose `TOP (` clause has not closed yet.
struct OpenTop {
    write: Write,
    /// The line of the write keyword, which is where a refusal points.
    line: u32,
    /// Where the keyword ends in the text: the order refusals are put in.
    at: usize,
    /// The parenthesis depth inside the clause, which its closing `)` leaves.
    depth: usize,
}

/// Keeps `blocked` as the refusal to give if it is the earliest in the text (`at` is where
/// its keyword ends).
fn hold(held: &mut Option<(usize, Blocked)>, at: usize, blocked: Blocked) {
    if held.as_ref().is_none_or(|(first, _)| at < *first) {
        *held = Some((at, blocked));
    }
}

impl<'a> Guard<'a> {
    fn lexer(&self) -> Lexer<'a> {
        Lexer::metered(self.sql, self.work)
    }

    /// What `--allow-write` would do with SQL sqlh doesn't know. `--check --allow-write` still
    /// only compiles (`RunPolicy::wrap`), so under `--check` the advice can't promise a run.
    fn as_written(&self) -> &'static str {
        if self.compile_only {
            " to compile it as written"
        } else {
            " to run it as written"
        }
    }

    /// The refusal of a call of `READS_A_URL` on `line`. It writes nothing, so the reason says what
    /// it does instead, as decision 55's does.
    fn reads_a_url(&self, line: u32) -> Blocked {
        Blocked::unknown(
            line,
            "sys.fn_ledger_retrieve_digests_from_url is not allowed in read-only mode: it reads \
             from a URL the query names, which can carry text off the server"
                .into(),
            self.as_written(),
        )
    }

    /// Under `--check`, input must not touch NOEXEC: `SET NOEXEC OFF` would let the rest of
    /// the batch, and every later batch, run for real.
    fn check_compile_only(&self) -> Result<(), Blocked> {
        match self.lexer().find(|t| t.spells_word("NOEXEC")) {
            Some(token) => Err(Blocked {
                line: token.line,
                reason: "SET NOEXEC can't be used with --check: switching it off would run the \
                         SQL instead of only compiling it"
                    .into(),
                advice: "Remove SET NOEXEC (--check sets it already); write a column named \
                         NOEXEC as [NOEXEC]. --allow-write doesn't lift this"
                    .into(),
                lifted_by_write: false,
                instead: Some(
                    "Remove SET NOEXEC (the check tool sets it already); write a column named \
                     NOEXEC as [NOEXEC]"
                        .into(),
                ),
            }),
            None => Ok(()),
        }
    }

    fn check_writes(&self) -> Result<(), Blocked> {
        let start = self.lexer();
        if starts_an_implicit_call(&start)
            && let Some(first) = start.ahead(0)
        {
            self.check_proc(first.line, &start, "a procedure call", true)?;
        }
        // `lex` is always just past `token`, which is where every lookahead starts.
        let mut lex = start;
        // The `TOP (` clauses of INSERT, UPDATE and DELETE that are still open, outermost
        // first. A write's target follows its clause's `)`, so instead of scanning ahead to it
        // from every such keyword (quadratic when they nest), the single pass counts
        // parentheses and finishes each check when its clause closes.
        let mut open: Vec<OpenTop> = Vec::new();
        let mut depth = 0usize;
        // The refusal that comes first in the text. One found while a clause is open is held
        // until the clauses before it have closed, because one of them may refuse too, and the
        // refusal is the earliest keyword's, as it is when each target is looked up at once.
        let mut held: Option<(usize, Blocked)> = None;
        let mut stats_call = StatsCallSeen::default();
        // The token before this one: a call of `READS_A_URL` is its name and a `(`, and comparing
        // the name there alone keeps the comparison off every other word.
        let mut before: Option<Token<'a>> = None;
        // Whether `before` is a `)` that closed a `TOP (` clause: `DELETE TOP (1) #t` names its
        // target there.
        let mut closed_top = false;
        // The token before the last `(`, or before the first of several: `t (([XLOCK]))` is a hint
        // too.
        let mut opener: Option<Token<'a>> = None;
        while let Some(token) = lex.next() {
            let call_on = stats_call.read(&token);
            let named = before.replace(token);
            let after_top = std::mem::take(&mut closed_top);
            match token.kind {
                Kind::Punct('(') => {
                    depth += 1;
                    if named.is_none_or(|t| t.kind != Kind::Punct('(')) {
                        opener = named;
                    }
                    if let Some(line) = call_on
                        && held.is_none()
                        && let Err(blocked) = check_physical_stats(line, &lex)
                    {
                        if open.is_empty() {
                            return Err(blocked);
                        }
                        hold(&mut held, lex.pos, blocked);
                    }
                    if let Some(name) = named
                        && held.is_none()
                        && name.spells_name(READS_A_URL)
                        && mostly_spelled(name.name, READS_A_URL)
                    {
                        let blocked = self.reads_a_url(name.line);
                        if open.is_empty() {
                            return Err(blocked);
                        }
                        hold(&mut held, lex.pos, blocked);
                    }
                }
                Kind::Punct(')') => {
                    if open.last().is_some_and(|top| top.depth == depth)
                        && let Some(top) = open.pop()
                    {
                        closed_top = true;
                        if let Err(blocked) = self.finish_write(top.write, top.line, &lex) {
                            hold(&mut held, top.at, blocked);
                        }
                    }
                    depth = depth.saturating_sub(1);
                }
                // Both servers take a quoted hint alone in the parentheses after a table's name
                // (`WITH ([XLOCK])` is error 102). Whether the name is a table's or a function's
                // can't be told surely from the text (after a derived table, a join's `ON` or
                // `APPLY`), so any name counts; a column can be written with its table's.
                Kind::Quoted
                    if held.is_none()
                        && named.is_some_and(|t| t.kind == Kind::Punct('('))
                        && lex.kind(0) == Some(Kind::Punct(')'))
                        && opener.is_some_and(|t| match t.kind {
                            Kind::Word => can_name_a_table(t.name),
                            kind => matches!(kind, Kind::Quoted | Kind::Temp),
                        })
                        && let Some(hint) = lock_hint(token.name) =>
                {
                    let column = format!("t.{}", shown(token.text));
                    let blocked = self.holds_locks(token.line, hint, Some(&column));
                    if open.is_empty() {
                        return Err(blocked);
                    }
                    hold(&mut held, lex.pos, blocked);
                }
                // A write to `#t` is to scratch, but an alias or a CTE can be named so, and a
                // write through it reaches the table behind it (decision 61).
                // A quoted name that starts with ASCII other than `#` can't read as a temp table's
                // (`reads_as_temp`), so most quoted names cost one byte's look.
                Kind::Temp | Kind::Quoted
                    if held.is_none()
                        && (token.kind == Kind::Temp
                            || token
                                .name
                                .as_bytes()
                                .first()
                                .is_some_and(|&b| b == b'#' || !b.is_ascii())) =>
                {
                    if let Some(blocked) =
                        temp_alias(&token, named.as_ref(), after_top, &lex, self.as_written())
                    {
                        if open.is_empty() {
                            return Err(blocked);
                        }
                        hold(&mut held, lex.pos, blocked);
                    }
                }
                // Once something is held, a later keyword can't come first.
                Kind::Word if held.is_none() => {
                    let before = named.as_ref();
                    if let Err(blocked) = self.classify(&token, before, &lex, depth, &mut open) {
                        if open.is_empty() {
                            return Err(blocked);
                        }
                        hold(&mut held, lex.pos, blocked);
                    }
                }
                _ => {}
            }
            if open.is_empty()
                && let Some((_, blocked)) = held.take()
            {
                return Err(blocked);
            }
        }
        // Clauses never closed read to the end of the input and found no target.
        while let Some(top) = open.pop() {
            if let Err(blocked) = self.finish_write(top.write, top.line, &lex) {
                hold(&mut held, top.at, blocked);
            }
        }
        match held {
            Some((_, blocked)) => Err(blocked),
            None => Ok(()),
        }
    }

    /// Classifies one word of the batch; `lex` is just past it, and `before` is the token before
    /// it. A write with a `TOP (` clause is checked when the clause closes: it is added to `open`
    /// here (`depth` is the parenthesis depth before the clause's own).
    fn classify(
        &self,
        token: &Token<'a>,
        before: Option<&Token<'a>>,
        lex: &Lexer<'a>,
        depth: usize,
        open: &mut Vec<OpenTop>,
    ) -> Result<(), Blocked> {
        let mut buf = [0; KEYWORD_MAX];
        let line = token.line;
        // `MERGE`'s own actions (`WHEN MATCHED THEN UPDATE SET ...`) write to its target, which its
        // arm has checked. Nothing else puts one of them after `THEN`: in a `CASE` an expression
        // goes there, and none starts with a reserved word.
        let merge_action = before.is_some_and(|t| t.is_word("THEN"));
        match keyword(token.name, &mut buf) {
            "INSERT" | "UPDATE" | "DELETE" if merge_action => {}
            "INSERT" => self.write_after_top(Write::Insert, line, lex, depth, open)?,
            "INTO" => self.require_scratch(line, lex, "INTO")?,
            // Statistics of a temp table are the session's own, and the rollback drops the table
            // (decision 26(a)'s scratch additions).
            "UPDATE" if lex.word_is(0, "STATISTICS") => {
                self.require_scratch(line, &lex.after(1), "UPDATE STATISTICS")?;
            }
            "UPDATE" => self.write_after_top(Write::Update, line, lex, depth, open)?,
            "DELETE" => self.write_after_top(Write::Delete, line, lex, depth, open)?,
            "TRUNCATE" => self.require_table(line, lex, "TRUNCATE TABLE")?,
            "ALTER" if lex.word_is(0, "TABLE") => {
                let after = self.past_scratch(line, &lex.after(1), "ALTER TABLE")?;
                self.check_switch(line, &after)?;
            }
            "ALTER" if lex.word_is(0, "INDEX") && lex.word_is(2, "ON") => {
                self.require_scratch(line, &lex.after(3), "ALTER INDEX")?;
            }
            "ALTER" => return Err(self.blocked(line, &ddl_statement("ALTER", lex))),
            "CREATE" => {
                let mut j = lex.clone();
                while j
                    .word(0)
                    .is_some_and(|w| in_list(&["UNIQUE", "CLUSTERED", "NONCLUSTERED"], w))
                {
                    j = j.after(1);
                }
                if j.word_is(0, "TABLE") {
                    self.require_scratch(line, &j.after(1), "CREATE TABLE")?;
                } else if j.word_is(0, "INDEX") && j.word_is(2, "ON") {
                    // CREATE INDEX name ON #t
                    self.require_scratch(line, &j.after(3), "CREATE INDEX")?;
                } else if j.word_is(0, "STATISTICS") && j.word_is(2, "ON") {
                    self.require_scratch(line, &j.after(3), "CREATE STATISTICS")?;
                } else if j.word_is(0, "OR") && j.word_is(1, "ALTER") {
                    let what = ddl_statement("CREATE OR ALTER", &j.after(2));
                    return Err(self.blocked(line, &what));
                } else {
                    return Err(self.blocked(line, &ddl_statement("CREATE", &j)));
                }
            }
            "DROP" => {
                if !lex.word_is(0, "TABLE") {
                    // Named as ALTER and CREATE are (decision 67): `DROP DATABASE` and `DROP INDEX`
                    // tell an agent more than a bare `DROP`.
                    return Err(self.blocked(line, &ddl_statement("DROP", lex)));
                }
                let mut j = lex.after(1);
                if j.word_is(0, "IF") && j.word_is(1, "EXISTS") {
                    j = j.after(2);
                }
                loop {
                    let mut next = self.past_scratch(line, &j, "DROP TABLE")?;
                    if next.next().is_none_or(|t| t.kind != Kind::Punct(',')) {
                        break;
                    }
                    j = next;
                }
            }
            "ADD" => {
                if let Some(added) = added_to_a_module_or_column(lex) {
                    return Err(self.blocked(line, added));
                }
            }
            "EXEC" | "EXECUTE" => self.check_exec(line, lex)?,
            "SET" => {
                self.check_contention_set(line, lex)?;
                if self.reused_session
                    && let Some(what) = set_of_unknown_state(lex)
                {
                    return Err(session_state(line, what));
                }
            }
            "OPEN" if self.reused_session => {
                if let Some(what) = open_of_key(lex) {
                    return Err(session_state(line, what));
                }
            }
            "BEGIN" => {
                let next = lex.word(0).unwrap_or("");
                if spells(next, "DIALOG") {
                    return Err(self.blocked(line, "BEGIN DIALOG"));
                }
                if let Some(w) = find_entry(&["TRAN", "TRANSACTION", "DISTRIBUTED"], next) {
                    return Err(self.blocked(line, &format!("BEGIN {w}")));
                }
            }
            "DBCC" => {
                let command = lex.word(0).unwrap_or("");
                if !in_list(DBCC_READ, command) {
                    return Err(self.unknown_dbcc(line, command, lex));
                }
                if let Some((checked, form)) = DBCC_CHECKED
                    .iter()
                    .find(|(checked, _)| checked.eq_ignore_ascii_case(command))
                    && !dbcc_form(checked, &lex.after(1))
                {
                    return Err(Blocked::write_or(
                        line,
                        format!("DBCC {checked} {}", dbcc_otherwise(checked)),
                        format!("Write it as {form} to only read"),
                        self.as_written(),
                    ));
                }
            }
            // Sequence allocation survives a rollback, so the wrapper can't undo it.
            "NEXT" if lex.spells(0, "VALUE") && lex.word_is(1, "FOR") => {
                return Err(Blocked::write(
                    line,
                    format!(
                        "NEXT VALUE FOR {} advances a sequence, which a rollback can't undo",
                        self.name_at(&lex.after(2))
                    ),
                ));
            }
            // Neither makes a MERGE, whose target can't be a reserved word: these are the join and
            // union hints (`INNER MERGE JOIN`, `OPTION (MERGE UNION)`).
            "MERGE" if is_merge_hint(lex) => {}
            // `MERGE INTO #t` (decision 26(a)). Not reserved, so without `INTO` and a temp table
            // after it, `merge` may be a column, and the arm below says so.
            "MERGE" if lex.word_is(0, "INTO") => {
                self.require_scratch(line, &lex.after(1), "MERGE INTO")?;
            }
            // Without `INTO`, `merge #t` can be a table named merge and its alias, so the temp
            // table is taken only after `INTO`, where decision 61's check knows it. A global
            // temp table, or a name a dot continues, is no scratch table even after `INTO`, so
            // it keeps the blocked word's refusal.
            "MERGE"
                if lex.ahead(0).is_some_and(|t| {
                    matches!(t.kind, Kind::Temp | Kind::Var) && !t.text.starts_with("##")
                }) && lex.kind(1) != Some(Kind::Punct('.')) =>
            {
                return Err(Blocked::write_or(
                    line,
                    format!(
                        "MERGE {} is read as a write to a temp table only after INTO",
                        self.name_at(lex)
                    ),
                    format!("Write it as MERGE INTO {}", self.name_at(lex)),
                    self.as_written(),
                ));
            }
            // Read-only from a local file (decision 106).
            "RESTORE" => self.check_restore(token, lex)?,
            // The read `runs_alone` lets past the classifier, here with other SQL: it can't run
            // in the wrapper, and the rest needs it (decision 26(d) as amended by 106).
            "KILL"
                if lex.kind(0) == Some(Kind::Num)
                    && lex.word_is(1, "WITH")
                    && lex.word_is(2, "STATUSONLY") =>
            {
                return Err(Blocked::write_or(
                    line,
                    "KILL ... WITH STATUSONLY runs only by itself, once: a transaction refuses \
                     it (error 6115), and other SQL, a repeat or a compile-only check needs one"
                        .into(),
                    "Run it alone and once, with no other statement or batch".into(),
                    self.as_written(),
                ));
            }
            // A message number is looked up in sys.messages, where 669 are event-logged: raised at
            // any severity up to 18, which needs no WITH LOG, it reaches the logs below, where an
            // Agent alert on its number or severity can page an operator or run a job (decision
            // 59). A variable can hold a number; only a quoted message is raised as 50000, unlogged.
            "RAISERROR" if !quotes_its_message(lex) => {
                return Err(Blocked::write_or(
                    line,
                    "RAISERROR with a message number, or a variable that can hold one, can write \
                     to the error log, which a rollback can't undo"
                        .into(),
                    "Quote the message instead, as in RAISERROR('%s', 16, 1, @msg)".into(),
                    self.as_written(),
                ));
            }
            // What reaches the server's log and the Windows application log stays there, and at
            // severity 20 and above it also ends the connection (DESIGN.md §7).
            "WITH" if with_log(lex) => {
                return Err(Blocked::write_or(
                    line,
                    "RAISERROR ... WITH LOG writes to the error log, which a rollback can't undo"
                        .into(),
                    "Leave WITH LOG out".into(),
                    " if the write is intended",
                ));
            }
            // A plain `UPDATE ? would write` would point at no target. A trigger's `FOR UPDATE`
            // never gets here: its CREATE or ALTER is refused first.
            "FOR" if lex.word_is(0, "UPDATE") => {
                return Err(Blocked::write_or(
                    line,
                    "FOR UPDATE declares a cursor to write through".into(),
                    "Leave FOR UPDATE out to only read".into(),
                    " if the write is intended",
                ));
            }
            // A model named inside a call (decision 57): `AI_GENERATE_EMBEDDINGS`, refused above,
            // was its one read-only use, and `VECTOR_DISTANCE(N'x' USE MODEL m)` ended its session
            // with a stack dump on SQL Server 2025 RTM (DESIGN.md §7). At depth 0, `USE model` is
            // the statement that switches to the model database.
            "USE" if depth > 0 && lex.spells(0, "MODEL") => {
                return Err(Blocked::unknown(
                    line,
                    "USE MODEL is not allowed in read-only mode: it names an external model, \
                     which can send text to an outside endpoint"
                        .into(),
                    self.as_written(),
                ));
            }
            // Anywhere, not only where a hint goes: a table list is only guessed at from the text
            // (`uncommitted_reads`), and a missed lock hint blocks other sessions.
            word if LOCK_HINTS.contains(&word) => {
                // In brackets alone in parentheses, it is refused again after a name.
                let column = format!("[{0}], or t.[{0}] in parentheses", shown(token.text));
                return Err(self.holds_locks(line, word, Some(&column)));
            }
            word if BLOCKED.contains(&word) => {
                return Err(Blocked::write(
                    line,
                    format!(
                        "{word} is not allowed in read-only mode (if it is a column name, write it as [{}])",
                        shown(token.text)
                    ),
                ));
            }
            "" if token.is_word(SENDS_TEXT_OUT) => {
                return Err(Blocked::unknown(
                    line,
                    format!(
                        "{SENDS_TEXT_OUT} is not allowed in read-only mode: it can send its text to an outside endpoint (if it is a column name, write it as [{}])",
                        shown(token.text)
                    ),
                    self.as_written(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// The refusal of what holds locks past its statement: `what`, a hint or an isolation level.
    /// `column` is how to write a hint's word where it is a column's name instead.
    fn holds_locks(&self, line: u32, what: &str, column: Option<&str>) -> Blocked {
        let or_column = column.map_or_else(String::new, |written| {
            format!(
                " (if it is a column name, write it as {written}; where a column list defines \
                 it, use another name)"
            )
        });
        let reason = format!(
            "{what} holds its locks until the run ends, so other sessions wait on them{or_column}"
        );
        // Asked for to lock ahead of a write, which a read-only run has none of, or for one
        // consistent view, which a snapshot gives without locks.
        let for_writing = ["TABLOCKX", "UPDLOCK", "XLOCK"].contains(&what);
        if for_writing || self.snapshot {
            let advice = "Remove it: a read without it releases its locks as it goes";
            return contention(line, reason, advice.into(), None);
        }
        contention(
            line,
            reason,
            "Remove it; if the run needs one consistent view, add --snapshot, in place of any \
             --read-uncommitted"
                .into(),
            Some(
                "Remove it (snapshot = true in the profile, in place of any read_uncommitted, gives \
                 one consistent view)"
                    .into(),
            ),
        )
    }

    /// Refuses a `SET`, at `after`, that makes other sessions wait or lose (decision 24): the
    /// levels that hold locks, a deadlock priority above LOW, and a longer lock timeout than the
    /// run's. And SNAPSHOT in a run that hasn't got it, which can only fail.
    ///
    /// Both servers take a list of the options that take a value, and apply each in turn:
    /// `SET DATEFIRST 1, LOCK_TIMEOUT -1` (R117). No other option can stand in one (102, 156, 195).
    fn check_contention_set(&self, line: u32, after: &Lexer<'a>) -> Result<(), Blocked> {
        let mut at = after.clone();
        // A `SET` ends the walk: it has one of its own, so a batch is walked once.
        while let Some(option) = at
            .next()
            .filter(|t| t.kind == Kind::Word && !t.is_word("SET"))
        {
            if in_list(&["TRAN", "TRANSACTION"], option.name) {
                if at.spells(0, "ISOLATION") && at.spells(1, "LEVEL") {
                    return self.check_isolation(line, &at.after(2));
                }
                break;
            }
            if option.spells_word("DEADLOCK_PRIORITY") {
                self.check_deadlock_priority(line, &at)?;
            } else if option.spells_word("LOCK_TIMEOUT") {
                self.check_lock_timeout(line, &at)?;
            }
            if !at_next_in_set_list(&mut at) {
                break;
            }
        }
        Ok(())
    }

    /// `check_contention_set`, for the isolation level at `level`.
    fn check_isolation(&self, line: u32, level: &Lexer<'a>) -> Result<(), Blocked> {
        const SET: &str = "SET TRANSACTION ISOLATION LEVEL";
        if level.spells(0, "SERIALIZABLE") {
            return Err(self.holds_locks(line, &format!("{SET} SERIALIZABLE"), None));
        }
        if level.spells(0, "REPEATABLE") && level.word_is(1, "READ") {
            return Err(self.holds_locks(line, &format!("{SET} REPEATABLE READ"), None));
        }
        // The wrapper has begun, under another level, before any of the SQL runs, so the first
        // table read fails and rolls it back, in whatever database (command-categories.md §10,
        // item 3).
        if level.spells(0, "SNAPSHOT") && !self.snapshot {
            return Err(contention(
                line,
                format!(
                    "{SET} SNAPSHOT can't work inside the run's read-only transaction, which has \
                     already begun (error 3951)"
                ),
                "Rerun with --snapshot, in place of any --read-uncommitted: it sets the level \
                 before the transaction begins"
                    .into(),
                Some(
                    "Remove it: a call can't set it, only the profile (snapshot = true, in place \
                     of any read_uncommitted)"
                        .into(),
                ),
            ));
        }
        Ok(())
    }

    /// `check_contention_set`, for the priority at `value`.
    fn check_deadlock_priority(&self, line: u32, value: &Lexer<'a>) -> Result<(), Blocked> {
        const RAISES: &str = "can make another session the deadlock victim instead of this one";
        let (shown, why) = match set_value(value) {
            SetValue::None => return Ok(()),
            SetValue::Number(-10..=-5) => return Ok(()),
            SetValue::Other(t) if t.spells_word("LOW") => return Ok(()),
            SetValue::Number(n) => (n.to_string().into(), RAISES),
            SetValue::Other(t) if t.kind == Kind::Word => (shown(t.text), RAISES),
            SetValue::Other(t) => (shown(t.text), "isn't a value sqlh can check"),
        };
        Err(contention(
            line,
            format!("SET DEADLOCK_PRIORITY {shown} {why}"),
            "Remove it: the run is already at LOW, and only LOW or -10 to -5 may be set".into(),
            None,
        ))
    }

    /// `check_contention_set`, for the timeout at `value`: a literal up to the run's own, which
    /// can only make sqlh give up sooner.
    fn check_lock_timeout(&self, line: u32, value: &Lexer<'a>) -> Result<(), Blocked> {
        let run_ms = match self.lock_timeout {
            0 => None,
            seconds => Some(config::lock_timeout_ms(seconds)),
        };
        let cap = run_ms.unwrap_or(LOCK_TIMEOUT_CAP_MS);
        let within = format!("Set 0 to {cap} (milliseconds)");
        let (reason, flag) = match set_value(value) {
            SetValue::None => return Ok(()),
            SetValue::Number(ms) if (0..=cap).contains(&ms) => return Ok(()),
            SetValue::Other(t) => {
                let reason = format!(
                    "SET LOCK_TIMEOUT {} isn't a number sqlh can check",
                    shown(t.text)
                );
                return Err(contention(line, reason, within, None));
            }
            SetValue::Number(ms) if ms < 0 => (
                format!("SET LOCK_TIMEOUT {ms} would wait for a lock without limit"),
                0,
            ),
            SetValue::Number(ms) => {
                let most = match run_ms {
                    Some(_) => format!("the run's lock timeout ({} s)", self.lock_timeout),
                    None => format!(
                        "{} s, the most the SQL may set when the run has no lock timeout",
                        cap / 1000
                    ),
                };
                // Rounded up, so that the SQL passes as it is in the rerun.
                let seconds = u32::try_from(ms.unsigned_abs().div_ceil(1000)).unwrap_or(u32::MAX);
                (
                    format!("SET LOCK_TIMEOUT {ms} would wait longer than {most}"),
                    if seconds > config::MAX_LOCK_TIMEOUT {
                        0
                    } else {
                        seconds
                    },
                )
            }
        };
        let advice = match (flag, run_ms) {
            (0, None) => "Remove it: the run has no lock timeout already".into(),
            (0, Some(_)) => format!("{within}, or rerun with --lock-timeout 0 and without it"),
            (seconds, _) => format!("{within}, or rerun with --lock-timeout {seconds}"),
        };
        let mcp = format!("{within}; only the profile's lock_timeout allows more");
        Err(contention(line, reason, advice, Some(mcp)))
    }

    /// A write keyword (`what`, on `line`) whose target follows `lex`. After a `TOP n` or
    /// nothing, the target is checked at once. After `TOP (`, the clause is entered in `open`
    /// and the check is made at its closing parenthesis (see `check_writes`). `depth` is the
    /// parenthesis depth before the clause's own.
    fn write_after_top(
        &self,
        what: Write,
        line: u32,
        lex: &Lexer<'a>,
        depth: usize,
        open: &mut Vec<OpenTop>,
    ) -> Result<(), Blocked> {
        if !lex.word_is(0, "TOP") {
            return self.finish_write(what, line, lex);
        }
        if lex.kind(1) != Some(Kind::Punct('(')) {
            return self.finish_write(what, line, &lex.after(2));
        }
        if open.len() >= MAX_OPEN_TOP {
            return Err(too_complex(
                line,
                &format!("TOP ( clauses are nested more than {MAX_OPEN_TOP} deep"),
            ));
        }
        open.push(OpenTop {
            write: what,
            line,
            at: lex.pos,
            // The depth the main pass has once it has read the clause's own `(`.
            depth: depth + 1,
        });
        Ok(())
    }

    /// The write `what` on `line` has its target at `after`, past any `TOP` clause but for its
    /// `PERCENT`, a reserved word, so no target's name.
    fn finish_write(&self, what: Write, line: u32, after: &Lexer<'a>) -> Result<(), Blocked> {
        let past_percent;
        let after = if after.word_is(0, "PERCENT") {
            past_percent = after.after(1);
            &past_percent
        } else {
            after
        };
        let (name, skipped) = match what {
            Write::Insert => ("INSERT", "INTO"),
            Write::Update => ("UPDATE", ""),
            Write::Delete => ("DELETE", "FROM"),
        };
        let target = if !skipped.is_empty() && after.word_is(0, skipped) {
            after.after(1)
        } else {
            after.clone()
        };
        self.require_scratch(line, &target, name)
    }

    /// The token at `target` must be a session temp table (`#t`) or a table variable (`@t`), and
    /// the whole name. With a dot after it, its first part is a database, a schema or a linked
    /// server (`#x.dbo.t`: the servers' 2702 and 7202 name it so), and no real target has one.
    /// Global temp tables (`##t`) are shared with other sessions, so writing to them blocks.
    /// `line` is the line of the keyword that makes the write.
    fn require_scratch(&self, line: u32, target: &Lexer<'a>, what: &str) -> Result<(), Blocked> {
        self.past_scratch(line, target, what).map(|_| ())
    }

    /// `require_scratch`, and the position just past the name, for what comes after it: a list's
    /// next name is read from there, so that a `DROP TABLE` list costs no more reads a name.
    fn past_scratch(
        &self,
        line: u32,
        target: &Lexer<'a>,
        what: &str,
    ) -> Result<Lexer<'a>, Blocked> {
        let mut after = target.clone();
        match after.next() {
            Some(t) if t.kind == Kind::Temp && t.text.starts_with("##") => {
                Err(global_temp(line, what, &shown(t.text)))
            }
            Some(t)
                if matches!(t.kind, Kind::Temp | Kind::Var)
                    && after.kind(0) != Some(Kind::Punct('.')) =>
            {
                Ok(after)
            }
            _ => Err(self.not_scratch(line, target, what)),
        }
    }

    /// The refusal of a target that isn't a bare `#t` or `@t`. A temp table written another way
    /// (`[#t]`, `tempdb..#t`) is still refused, since the rule stays one token's, but the advice
    /// says what would pass: `--allow-write` may be no way out.
    fn not_scratch(&self, line: u32, target: &Lexer<'a>, what: &str) -> Blocked {
        let name = self.name_at(target);
        match temp_written_otherwise(target) {
            Some(temp) if temp.starts_with("##") => global_temp(line, what, &name),
            Some(temp) => Blocked::write_or(
                line,
                format!("{what} {name} isn't read as a temp table: only the bare name is"),
                format!("Write it as {temp}"),
                " if the write is intended",
            ),
            None => self.blocked(line, &format!("{what} {name}")),
        }
    }

    /// `after` is just past the name of an `ALTER TABLE`'s scratch table. A switch moves its rows
    /// to the table after `TO`, which has to be scratch too. `[PARTITION n]` comes between, a few
    /// tokens; a temp table has no use for a longer expression, so one is refused.
    fn check_switch(&self, line: u32, after: &Lexer<'a>) -> Result<(), Blocked> {
        if !after.spells(0, "SWITCH") {
            return Ok(());
        }
        let mut at = after.after(1);
        for _ in 0..MAX_BEFORE_SWITCH_TO {
            let Some(t) = at.next() else {
                break;
            };
            if t.is_word("TO") {
                return self.require_scratch(line, &at, "ALTER TABLE ... SWITCH TO");
            }
        }
        Err(self.blocked(line, "ALTER TABLE ... SWITCH"))
    }

    /// `RESTORE`, whose next word is at `after`: only the header reads from a local file pass
    /// (decision 106), `RESTORE HEADERONLY | FILELISTONLY | LABELONLY FROM DISK = N'<path>'`, more
    /// such disks, and `WITH FILE = <number>`. They ran inside the wrapper on SQL Server 2016 and
    /// 2025 (command-categories.md §10 item 2) and need `CREATE DATABASE`.
    fn check_restore(&self, token: &Token<'a>, after: &Lexer<'a>) -> Result<(), Blocked> {
        let line = token.line;
        let Some(read) = after
            .word(0)
            .and_then(|w| find_entry(&["HEADERONLY", "FILELISTONLY", "LABELONLY"], w))
        else {
            if after.word_is(0, "VERIFYONLY") {
                return Err(Blocked::write_or(
                    line,
                    "RESTORE VERIFYONLY reads every page of the backup".into(),
                    "Read its header with RESTORE HEADERONLY instead".into(),
                    self.as_written(),
                ));
            }
            return Err(Blocked::write(
                line,
                format!(
                    "RESTORE is not allowed in read-only mode (if it is a column name, write it \
                     as [{}])",
                    shown(token.text)
                ),
            ));
        };
        let form = || {
            Blocked::write_or(
                line,
                format!(
                    "RESTORE {read} is taken only as RESTORE {read} FROM DISK = N'<path>' \
                     [WITH FILE = <number>]"
                ),
                "Leave the other options out".into(),
                self.as_written(),
            )
        };
        if !after.word_is(1, "FROM") {
            return Err(form());
        }
        let mut at = after.after(2);
        let mut disk = 0u32;
        loop {
            if !at.word_is(0, "DISK") || at.kind(1) != Some(Kind::Punct('=')) {
                return Err(form());
            }
            let Some(path) = at.ahead(2).filter(|t| t.kind == Kind::Str) else {
                return Err(form());
            };
            disk += 1;
            // A refusal names the disk by its place, never the path: a URL can carry a signed
            // token (R84).
            let refuse = |why: String, advice: &str| {
                Blocked::write_or(
                    line,
                    format!("RESTORE {read}'s DISK {disk} {why}"),
                    advice.into(),
                    self.as_written(),
                )
            };
            let Some((value, national)) = string_value(&path) else {
                return Err(form());
            };
            // Without the `N` the path goes to the database's code page by best fit first, where
            // `'＼＼host＼s'` arrives as `\\host\s` and `'：／／'` as `://` (both servers, found by
            // slice 3's internal review): what it names depends on the code page, so only ASCII
            // is read as written.
            if !national && !value.is_ascii() {
                return Err(refuse(
                    "is a path without N, which is converted to the database's code page first, \
                     where characters beyond ASCII can become \\ or /"
                        .into(),
                    "Write the path as N'<path>'",
                ));
            }
            if in_namespace(&value) {
                return Err(refuse(
                    r"starts with a Windows namespace prefix (\\?\, \\.\ or \??\), which can lead to a share or a device as well as a file".into(),
                    r"Name the file by its drive path, as D:\Backup\<file>.bak",
                ));
            }
            if !is_local_path(&value) {
                return Err(refuse(
                    "names a path on another host, which the server would open".into(),
                    "Copy the backup to a disk on the server and name that path",
                ));
            }
            if let Some(device) = device_named(&value) {
                return Err(refuse(
                    format!("names the Windows device {device}, not a file"),
                    "Name a backup file on a disk of the server",
                ));
            }
            at = at.after(3);
            if at.kind(0) != Some(Kind::Punct(',')) {
                break;
            }
            at = at.after(1);
        }
        if at.word_is(0, "WITH") {
            let number = at.ahead(3).filter(|t| {
                t.kind == Kind::Num
                    && !t.text.is_empty()
                    && t.text.bytes().all(|b| b.is_ascii_digit())
            });
            if !at.word_is(1, "FILE") || at.kind(2) != Some(Kind::Punct('=')) || number.is_none() {
                return Err(form());
            }
            at = at.after(4);
        }
        if !ends_a_statement(&at) {
            return Err(form());
        }
        Ok(())
    }

    /// `KEYWORD TABLE #t` is allowed; anything else after KEYWORD blocks. `after` is the
    /// position just past the keyword, which is on `line`.
    fn require_table(&self, line: u32, after: &Lexer<'a>, what: &str) -> Result<(), Blocked> {
        if after.word_is(0, "TABLE") {
            self.require_scratch(line, &after.after(1), what)
        } else {
            Err(self.blocked(line, what))
        }
    }

    /// `after` is the position just past the EXEC keyword, which is on `line`; a refusal is
    /// reported there, whatever follows the keyword and wherever it is.
    fn check_exec(&self, line: u32, after: &Lexer<'a>) -> Result<(), Blocked> {
        let mut name = after.clone();
        match after.kind(0) {
            Some(Kind::Punct('(')) => return Err(self.blocked(line, "EXEC (dynamic SQL)")),
            Some(Kind::Var) if after.kind(1) == Some(Kind::Punct('=')) => name = after.after(2),
            Some(Kind::Var) => {
                return Err(self.blocked(line, "EXEC of a procedure named by a variable"));
            }
            _ => {}
        }
        if name.word_is(0, "AS") {
            return self.check_execute_as(line, &name.after(1));
        }
        self.check_proc(line, &name, "EXEC", false)
    }

    /// `EXECUTE AS`, whose next word is at `after`: `USER` or `LOGIN = N'<name>'` passes in a CLI
    /// read-only run (decision 26(e)), so a DBA can ask what a principal may read; `IMPERSONATE`
    /// is the boundary. Its context outlives the wrapper's rollback and the batch (measured on
    /// SQL Server 2016 and 2025, command-categories.md §10 item 4), which the CLI's session ends
    /// with, and which `sqlh mcp`'s reset isn't yet known to clear (§10 item 5).
    fn check_execute_as(&self, line: u32, after: &Lexer<'a>) -> Result<(), Blocked> {
        let principal = after
            .word(0)
            .and_then(|w| find_entry(&["USER", "LOGIN"], w));
        let shaped = principal.is_some()
            && after.kind(1) == Some(Kind::Punct('='))
            && after.kind(2) == Some(Kind::Str);
        let Some(principal) = principal.filter(|_| shaped) else {
            return Err(Blocked::write_or(
                line,
                "EXECUTE AS is taken only as EXECUTE AS USER = N'<name>' or LOGIN = N'<name>'"
                    .into(),
                "Write it as EXECUTE AS USER = N'<name>'".into(),
                self.as_written(),
            ));
        };
        // `WITH NO REVERT` and `WITH COOKIE` keep the context past a plain `REVERT`.
        if after.word_is(3, "WITH") {
            return Err(Blocked::write_or(
                line,
                format!(
                    "EXECUTE AS {principal} ... WITH keeps the impersonation past a plain REVERT"
                ),
                "Leave the WITH clause out, and end the statement with ; if a WITH statement \
                 follows it"
                    .into(),
                self.as_written(),
            ));
        }
        if self.reused_session {
            return Err(session_state(line, "EXECUTE AS"));
        }
        Ok(())
    }

    /// Checks the (possibly multi-part) procedure name starting at `start` against the
    /// allowlist. `line` is where a refusal is reported: the EXEC keyword's, or the first
    /// word of a batch. `batch_start` is true for the implicit call of a batch that begins
    /// with a word that is no statement keyword.
    fn check_proc(
        &self,
        line: u32,
        start: &Lexer<'a>,
        what: &str,
        batch_start: bool,
    ) -> Result<(), Blocked> {
        let mut parts = Dotted::new(start);
        let mut last = None;
        for part in parts.by_ref() {
            last = Some(part);
        }
        let end = parts.rest();
        let last = last.filter(|t| matches!(t.kind, Kind::Word | Kind::Quoted));
        let name = last.map_or("", |t| t.name);
        if in_list(MSDB_PROCS, name) {
            return self.check_msdb_proc(line, start, what, name);
        }
        if !in_list(PROCS, name) {
            let shown = self.name_at(start);
            if name.eq_ignore_ascii_case(FLUSH_PROC) {
                let reason = if batch_start {
                    shown
                } else {
                    format!("{what} {shown}")
                };
                // sqlh does know this one, so its reason doesn't say it can't tell.
                return Err(Blocked {
                    line,
                    reason: format!(
                        "{reason} isn't on sqlh's list of read-only procedures: it writes Query \
                         Store's in-memory data to disk"
                    ),
                    advice: FLUSH_INSTEAD.into(),
                    lifted_by_write: true,
                    instead: Some(FLUSH_INSTEAD.into()),
                });
            }
            if batch_start {
                // A batch that starts with an unknown word is run as a procedure call by SQL
                // Server, so a typo like `SELEC 1` lands here too.
                if shown.contains(BOM_SHOWN) {
                    return Err(stray_bom(line, &shown));
                }
                return Err(Blocked::write_or(
                    line,
                    format!(
                        "{shown} starts the batch, so SQL Server would run it as a stored \
                         procedure (a typo?); it isn't on sqlh's list of read-only procedures"
                    ),
                    "Fix it if it's a typo".into(),
                    self.as_written(),
                ));
            }
            return Err(Blocked::unknown(
                line,
                format!(
                    "{what} {shown} isn't on sqlh's list of read-only procedures, so sqlh can't \
                     tell what it does"
                ),
                self.as_written(),
            ));
        }
        let qualifier = self.local_system_qualifier(start);
        if qualifier == Qualifier::Other {
            // The policy, not a claim about what the name resolves to: it may well be the
            // system procedure, but another schema, database or linked server can name a
            // different one.
            return Err(Blocked::write_or(
                line,
                format!(
                    "{what} {}: only a bare, sys. or master. name is taken as the system \
                     procedure (another schema, database or linked server can name a different one)",
                    self.name_at(start)
                ),
                format!("Call it as sys.{}", shown(last.map_or("", |t| t.text))),
                self.as_written(),
            ));
        }
        // In a case-sensitive database `SP_WHO` and `SYS.sp_who` aren't the system procedure:
        // a user's procedure or schema so spelled ran in a read-only run, and the exact spelling
        // reached the system one beside a user's `dbo.sp_who` (both servers, decision 62). The
        // guard runs before connecting, so it can't know the database's collation.
        if qualifier == Qualifier::Cased || name.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(Blocked::write_or(
                line,
                format!(
                    "{what} {}: only the lowercase spelling is taken as the system procedure (in \
                     a case-sensitive database another case can name a different one)",
                    self.name_at(start)
                ),
                format!("Write it as {}", name.to_ascii_lowercase()),
                self.as_written(),
            ));
        }
        if let Some(arg) = ARG_CHECKS
            .iter()
            .find(|arg| arg.name.eq_ignore_ascii_case(name))
        {
            // `name;number` calls a numbered procedure (EXECUTE's `module_name [;number]`):
            // the arguments come after the number. No statement starts with a number, so the
            // `;` is no statement's end.
            let args = if end.kind(0) == Some(Kind::Punct(';')) && end.kind(1) == Some(Kind::Num) {
                end.after(2)
            } else {
                end
            };
            match self.breaks(&args, &arg.rule) {
                Some(false) => {}
                Some(true) if arg.offers_write => {
                    return Err(Blocked::write_or(
                        line,
                        arg.reason.into(),
                        arg.instead.into(),
                        "",
                    ));
                }
                Some(true) => {
                    return Err(Blocked {
                        line,
                        reason: arg.reason.into(),
                        advice: arg.instead.into(),
                        lifted_by_write: false,
                        instead: Some(arg.instead.into()),
                    });
                }
                None => {
                    return Err(too_complex(
                        line,
                        &format!(
                            "the arguments of {} have more than {MAX_ARG_PARENS} parentheses",
                            arg.name.to_ascii_lowercase()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Only these qualifications reach the real system procedure: none, `sys.`, `master.sys.`,
    /// `master.dbo.` and `master..`. Others can name a user procedure that shares the name, or
    /// a procedure on a linked server. `master`, `sys` and `dbo` in another case are `Cased`: a
    /// schema compares by its database's collation, and a database by the server's, so on a
    /// case-sensitive server `MASTER` can be another database (R54).
    fn local_system_qualifier(&self, start: &Lexer<'a>) -> Qualifier {
        // The parts of the name, the last of which is the procedure itself. Only the first
        // three can matter, so the rest are counted and not kept.
        let mut head = [""; 3];
        let mut count = 0usize;
        let mut after_dot = true;
        let mut push = |part: &'a str| {
            if let Some(slot) = head.get_mut(count) {
                *slot = part;
            }
            count += 1;
        };
        for t in Dotted::new(start) {
            if t.kind == Kind::Punct('.') {
                if after_dot {
                    push("");
                }
                after_dot = true;
            } else {
                push(t.name);
                after_dot = false;
            }
        }
        // Without the procedure name: [], ["SYS"] or ["MASTER", "SYS" | "DBO" | ""].
        let (database, schema) = match count.saturating_sub(1) {
            0 => return Qualifier::Local,
            1 if head[0].eq_ignore_ascii_case("SYS") => ("", head[0]),
            2 if head[0].eq_ignore_ascii_case("MASTER")
                && in_list(&["SYS", "DBO", ""], head[1]) =>
            {
                (head[0], head[1])
            }
            _ => return Qualifier::Other,
        };
        if database
            .bytes()
            .chain(schema.bytes())
            .any(|b| b.is_ascii_uppercase())
        {
            Qualifier::Cased
        } else {
            Qualifier::Local
        }
    }

    /// Whether a call's arguments break `rule` (`Some(true)`), or `None` if they have more than
    /// `MAX_ARG_PARENS` parentheses. `args_start` is the position just past the procedure's name,
    /// one of `ARG_CHECKS`.
    ///
    /// The scan ends at a `;` or a statement keyword outside parentheses, so the next call's
    /// own scan starts where this one stops. A scan can only read on to a later call (an
    /// `EXEC` is a statement keyword) with a parenthesis open, so each scan that reaches the
    /// `k`-th call after it has read a parenthesis from each of those calls' arguments, the
    /// ones in between included. With at most `MAX_ARG_PARENS` of them in a scan, no token is
    /// read by more than that many scans, and the work stays linear.
    fn breaks(&self, args_start: &Lexer<'a>, rule: &ArgRule) -> Option<bool> {
        let (param, place) = match *rule {
            ArgRule::Without { param, .. } => (param, 2),
            ArgRule::Only { param, .. } => (param, 1),
        };
        // A value passes only as one token, so the answer comes as soon as a token can't be it:
        // what the arguments say before the parenthesis limit still counts.
        let fits = |value: &Token<'a>| match *rule {
            ArgRule::Without { unless, .. } => unless.iter().any(|word| is_string(value, word)),
            ArgRule::Only { value: literal, .. } => literal.is(value),
        };
        let mut positional = 0;
        let mut arguments = 0;
        let mut depth = 0usize;
        let mut parens = 0usize;
        let mut arg_start = true;
        // Just past a named argument's `=`, where its value comes.
        let mut after_equals = false;
        // The argument the rule reads, while it is being read: how many tokens its value has; a
        // named one's `=` is still to come while `skip_equals`.
        let mut watching = false;
        let mut skip_equals = false;
        let mut tokens = 0usize;
        let mut passed = false;
        let mut scan = args_start.clone();
        while let Some(t) = scan.next() {
            if matches!(t.kind, Kind::Punct('(' | ')')) {
                parens += 1;
                if parens > MAX_ARG_PARENS {
                    return None;
                }
            }
            // Where a value goes, an unreserved word is the value (`sp_configure GET, 1`):
            // it ends no statement.
            let unreserved = (arg_start || after_equals) && in_list(UNRESERVED_STARTS, t.name);
            after_equals = depth == 0 && t.kind == Kind::Punct('=');
            match t.kind {
                Kind::Punct(';') if depth == 0 => break,
                Kind::Word if depth == 0 && !unreserved && in_list(STATEMENT_START, t.name) => {
                    break;
                }
                Kind::Punct('(') => depth += 1,
                Kind::Punct(')') => depth = depth.saturating_sub(1),
                Kind::Punct(',') if depth == 0 => {
                    if std::mem::take(&mut watching) {
                        if tokens == 0 {
                            return Some(true);
                        }
                        passed = true;
                    }
                    arg_start = true;
                    continue;
                }
                _ => {}
            }
            if arg_start {
                arg_start = false;
                arguments += 1;
                if matches!(rule, ArgRule::Only { .. }) && arguments > 1 {
                    return Some(true);
                }
                let named = t.kind == Kind::Var && scan.kind(0) == Some(Kind::Punct('='));
                if named {
                    // The server finds a parameter by its collation, under which an ignored or
                    // folded character (`@updateusage` with a joiner in it, a full-width letter)
                    // still names this one. None of these procedures has a parameter that needs
                    // one, so any other is the server's error 8145, and reading it as `param`
                    // costs nothing.
                    watching = t.name.eq_ignore_ascii_case(param) || !t.name.is_ascii();
                    skip_equals = true;
                    tokens = 0;
                    continue;
                }
                positional += 1;
                watching = positional == place;
                tokens = 0;
                skip_equals = false;
            }
            if watching {
                if std::mem::take(&mut skip_equals) {
                    continue;
                }
                tokens += 1;
                if tokens > 1 || !fits(&t) {
                    return Some(true);
                }
            }
        }
        if watching {
            if tokens == 0 {
                return Some(true);
            }
            passed = true;
        }
        Some(match *rule {
            ArgRule::Without { .. } => false,
            ArgRule::Only { optional, .. } => !(passed || optional && arguments == 0),
        })
    }

    /// The msdb rule (decision 26(a)): `name`, one of `MSDB_PROCS`, is taken only as
    /// `msdb.dbo.<name>`, in lower case, as `check_proc` takes the system procedures (decision 62).
    fn check_msdb_proc(
        &self,
        line: u32,
        start: &Lexer<'a>,
        what: &str,
        name: &str,
    ) -> Result<(), Blocked> {
        let lower = name.to_ascii_lowercase();
        let mut parts = [""; 3];
        let mut count = 0usize;
        let mut after_dot = true;
        for t in Dotted::new(start) {
            if t.kind == Kind::Punct('.') {
                if after_dot {
                    count += 1;
                }
                after_dot = true;
            } else {
                if let Some(slot) = parts.get_mut(count) {
                    *slot = t.name;
                }
                count += 1;
                after_dot = false;
            }
        }
        let [database, schema, _] = parts;
        if count != 3
            || !database.eq_ignore_ascii_case("MSDB")
            || !schema.eq_ignore_ascii_case("DBO")
        {
            return Err(Blocked::write_or(
                line,
                format!(
                    "{what} {}: only msdb.dbo.{lower} is taken as the msdb procedure (it exists \
                     only in msdb, and another database or schema can name a different one)",
                    self.name_at(start)
                ),
                format!("Call it as msdb.dbo.{lower}"),
                self.as_written(),
            ));
        }
        if [database, schema, name]
            .iter()
            .any(|part| part.bytes().any(|b| b.is_ascii_uppercase()))
        {
            return Err(Blocked::write_or(
                line,
                format!(
                    "{what} {}: only the lowercase spelling is taken as the msdb procedure (on \
                     a case-sensitive server another case can name a different one)",
                    self.name_at(start)
                ),
                format!("Write it as msdb.dbo.{lower}"),
                self.as_written(),
            ));
        }
        Ok(())
    }

    /// The dotted name starting at `at`, for messages: as written, but for what `shown` changes.
    /// A name has four parts at most, so what is past them is only counted.
    fn name_at(&self, at: &Lexer<'a>) -> String {
        let mut name = String::new();
        let mut left = 0;
        for (i, t) in Dotted::new(at).enumerate() {
            if i < SHOWN_NAME_TOKENS {
                name.push_str(&shown(t.text));
            } else {
                left += t.text.chars().count();
            }
        }
        if left > 0 {
            name.push_str(&format!("…[+{left}]"));
        }
        if name.is_empty() {
            "?".to_owned()
        } else {
            name
        }
    }

    /// A refusal for `what`, at the keyword on `line`.
    fn blocked(&self, line: u32, what: &str) -> Blocked {
        Blocked::write(line, format!("{what} would write"))
    }

    /// The refusal of a DBCC command not in `DBCC_READ`. `command` is the word at `after`, the
    /// position just past `DBCC`: empty when that is no bare word.
    fn unknown_dbcc(&self, line: u32, command: &str, after: &Lexer<'a>) -> Blocked {
        let name = if command.is_empty() {
            self.name_at(after)
        } else {
            shown(command).to_ascii_uppercase()
        };
        let reason = format!("DBCC {name} isn't on sqlh's list of read-only DBCC commands");
        match DBCC_INSTEAD
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(command))
        {
            Some((_, read)) => Blocked::write_or(line, reason, format!("Read {read} instead"), ""),
            None => Blocked::unknown(line, reason, self.as_written()),
        }
    }
}

/// The refusal of a write to `name`, a global temp table's.
fn global_temp(line: u32, what: &str, name: &str) -> Blocked {
    Blocked::write_or(
        line,
        format!("{what} {name} would write to a global temp table, which other sessions share"),
        "Use a #temp table".into(),
        "",
    )
}

/// How a refusal shows a byte order mark in a name.
const BOM_SHOWN: &str = "<U+FEFF>";

/// The refusal of a batch whose first word holds a byte order mark, where `script::decode` can't
/// have taken it: `-Q`, `sqlh mcp`, or a file's text past the first (`cat a.sql b.sql`). Raw, it
/// would read as a false reason (`SELECT starts the batch`), since the mark can't be seen. The
/// servers' answer to it is a syntax error, so the flag has nothing to offer.
fn stray_bom(line: u32, name: &str) -> Blocked {
    const REMOVE: &str = "Remove the mark";
    Blocked {
        line,
        reason: format!(
            "{name} starts the batch: U+FEFF is a byte order mark, which SQL Server doesn't read \
             as whitespace, so it would run this as a stored procedure"
        ),
        advice: REMOVE.into(),
        lifted_by_write: true,
        instead: Some(REMOVE.into()),
    }
}

/// The most of one token of a name a refusal shows: the longest a name can be (past 128 UTF-16
/// units it is the servers' error 103) and its two delimiters. The rest would cost a model its own
/// input back, up to `--max-output`, for a name that can't be real.
const SHOWN_TOKEN_CHARS: usize = 130;

/// The tokens a refusal shows of a dotted name: the four parts a name can have and their dots.
const SHOWN_NAME_TOKENS: usize = 7;

/// How many tokens are read for a switch's `TO`. `PARTITION $PARTITION.f(1)` has 7.
const MAX_BEFORE_SWITCH_TO: usize = 16;

/// `text`, for a refusal: cut and ended as other cut text is (DESIGN.md §4.4), with a byte order
/// mark, which can't be seen, written out.
fn shown(text: &str) -> std::borrow::Cow<'_, str> {
    let cut: std::borrow::Cow<'_, str> = match text.char_indices().nth(SHOWN_TOKEN_CHARS) {
        Some((at, _)) => format!("{}…[+{}]", &text[..at], text[at..].chars().count()).into(),
        None => text.into(),
    };
    if cut.contains('\u{FEFF}') {
        cut.replace('\u{FEFF}', BOM_SHOWN).into()
    } else {
        cut
    }
}

/// The bare name of a temp table written in a way the servers read as that table but the rule
/// doesn't: quoted, or in `tempdb`. Only if it can be written bare.
fn temp_written_otherwise<'a>(target: &Lexer<'a>) -> Option<&'a str> {
    let mut parts = 0;
    let mut dots = 0;
    let mut first = "";
    let mut last = None;
    for t in Dotted::new(target) {
        if t.kind == Kind::Punct('.') {
            dots += 1;
        } else {
            if parts == 0 {
                first = t.name;
            }
            parts += 1;
            last = Some(t);
        }
    }
    let last = last?;
    let written_otherwise = match (dots, parts) {
        (0, 1) => last.kind == Kind::Quoted,
        (2, 2 | 3) => first.eq_ignore_ascii_case("tempdb"),
        _ => false,
    };
    let bare = last.name.starts_with('#')
        && last.name.len() <= SHOWN_TOKEN_CHARS
        && last.name.bytes().all(word_char);
    (written_otherwise && bare).then_some(last.name)
}

/// Whether the `MERGE` just read is a join or union hint: the next word is reserved, so it can't be
/// the statement's target. Spelled exactly, since `MERGE JOIN<U+0218> USING ...` parses as the
/// statement.
fn is_merge_hint(after: &Lexer<'_>) -> bool {
    after.word_is(0, "JOIN") || after.word_is(0, "UNION")
}

/// Whether `token` can be read as a temp table's name: bare, or quoted with a `#` or `＃` that only
/// characters beyond ASCII come before. In SQL_Latin1_General_CP1_CI_AS, `#` and `＃` are the
/// characters equal to `#`, and 19,179 beyond ASCII vanish before a name, but none in ASCII, nor a
/// leading space (both servers, DESIGN.md §7); this reads every one beyond ASCII as vanishing, so
/// `[é#o]` counts and `[Änderung]` doesn't.
fn reads_as_temp(token: &Token<'_>) -> bool {
    if token.kind == Kind::Temp {
        return true;
    }
    for c in token.name.chars() {
        match c {
            '#' | '\u{FF03}' => return true,
            c if c.is_ascii() => return false,
            _ => {}
        }
    }
    false
}

/// Whether `before` is a word a real temp table's name (or a label's) follows, each reserved and
/// so spelled exactly. None of them comes just before an alias or a CTE's name.
fn precedes_a_temp_table(before: &Token<'_>) -> bool {
    // By length first, with no copy into `keyword`'s buffer: this runs at every temp table's name.
    let words: &[&str] = match before.name.len() {
        2 => &["ON", "TO"],
        4 => &["FROM", "GOTO", "INTO", "JOIN"],
        5 => &["TABLE"],
        6 => &["DELETE", "EXISTS", "INSERT", "UPDATE"],
        7 => &["PERCENT"],
        // Both servers reserve STATISTICS (156 as an alias), so it is never a table's name with
        // an alias after it.
        10 => &["REFERENCES", "STATISTICS"],
        15 => &["IDENTITY_INSERT"],
        _ => return false,
    };
    words.iter().any(|w| before.name.eq_ignore_ascii_case(w))
}

enum TempPlace {
    /// Where a temp table goes: after a word `precedes_a_temp_table` takes, a `TOP (` clause, a
    /// `(` or a `.`. An alias or a CTE's name never follows these.
    Table,
    /// After a `,`: a table in a list, unless a CTE's `AS (` follows.
    AfterComma,
    /// Anywhere else, where an alias or a CTE's name can be, unless a `.` or a `:` follows.
    Other,
}

/// Where the temp-like name just read stands, by the token `before` it.
fn temp_place(before: Option<&Token<'_>>, after_top: bool) -> TempPlace {
    let Some(before) = before else {
        return TempPlace::Other;
    };
    match before.kind {
        Kind::Punct('.' | '(') => TempPlace::Table,
        Kind::Punct(')') if after_top => TempPlace::Table,
        Kind::Punct(',') => TempPlace::AfterComma,
        Kind::Word if precedes_a_temp_table(before) => TempPlace::Table,
        _ => TempPlace::Other,
    }
}

/// The refusal of `token`, a name just read after `before` (`lex` is just past it), if it reads
/// as a temp table's name and stands where only an alias or a CTE's name can: not after what
/// `temp_place` calls a table's place, and not before a `.` (a qualifier) or a `:` (a label), which
/// an alias or a CTE's name never is; after a `,`, only before a CTE's `AS (` or column list.
/// Nothing is carried from token to token: state in the main pass cost it 3% to 8% on text with
/// no such name (measured).
fn temp_alias(
    token: &Token<'_>,
    before: Option<&Token<'_>>,
    after_top: bool,
    lex: &Lexer<'_>,
    as_written: &str,
) -> Option<Blocked> {
    // The first byte past the name and any ASCII whitespace settles the common cases with no
    // token read: `#a.x`, a label, and in a list anything that can't start `AS (` or a column
    // list. A comment, or a byte beyond ASCII, leaves it to the next token. The whitespace is read
    // again by the lexer, so this stays linear.
    let next = lex.sql.as_bytes()[lex.pos..]
        .iter()
        .copied()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    if matches!(next, Some(b'.' | b':')) || !reads_as_temp(token) {
        return None;
    }
    let undecided = |b: Option<u8>| b.is_some_and(|b| !b.is_ascii() || matches!(b, b'/' | b'-'));
    match temp_place(before, after_top) {
        TempPlace::Table => return None,
        TempPlace::AfterComma => {
            let may_define = undecided(next) || matches!(next, Some(b'A' | b'a' | b'('));
            if !(may_define && defines_a_cte(lex)) {
                return None;
            }
        }
        TempPlace::Other => {
            if undecided(next)
                && lex
                    .kind(0)
                    .is_some_and(|k| matches!(k, Kind::Punct('.' | ':')))
            {
                return None;
            }
        }
    }
    Some(Blocked::write_or(
        token.line,
        format!(
            "{} here isn't a temp table but an alias or a common table expression's name, \
             through which a write would reach the table behind it",
            shown(token.text)
        ),
        "Name it without the #".into(),
        as_written,
    ))
}

/// Whether `after`, just past a name, goes on as a CTE's definition does: `AS (`, or a list of
/// column names and `AS (`. Unlike `names_a_cte`, the `(` after `AS` is required, so `FROM #a,
/// #b AS b` isn't one.
fn defines_a_cte(after: &Lexer<'_>) -> bool {
    let mut at = after.clone();
    match at.next() {
        Some(t) if t.is_word("AS") => return at.kind(0) == Some(Kind::Punct('(')),
        Some(t) if t.kind == Kind::Punct('(') => {}
        _ => return false,
    }
    while at
        .next()
        .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Quoted | Kind::Temp))
    {
        match at.next().map(|t| t.kind) {
            Some(Kind::Punct(',')) => {}
            Some(Kind::Punct(')')) => {
                return at.word_is(0, "AS") && at.kind(1) == Some(Kind::Punct('('));
            }
            _ => return false,
        }
    }
    false
}

/// Whether the `RAISERROR` just read has a string literal as its first argument, read in one pass
/// (`Lexer::kind(1)` would read the `(` again).
fn quotes_its_message(after: &Lexer<'_>) -> bool {
    let mut at = after.clone();
    at.next().is_some_and(|t| t.kind == Kind::Punct('('))
        && at.next().is_some_and(|t| t.kind == Kind::Str)
}

/// Whether the options after a `WITH` just read include `LOG`, which only RAISERROR takes. Its
/// options are a comma's list of `LOG`, `NOWAIT` and `SETERROR`, any of them repeated, read by the
/// comparison (DESIGN.md §7); a CTE called one of them isn't such a list. Each `WITH` reads its own
/// list and no other, so this stays linear.
fn with_log(after: &Lexer<'_>) -> bool {
    let mut at = after.clone();
    while let Some(option) = at.next() {
        if option.spells_word("LOG") {
            return !names_a_cte(&at);
        }
        if !option.spells_word("NOWAIT") && !option.spells_word("SETERROR") {
            return false;
        }
        if at.next().is_none_or(|t| t.kind != Kind::Punct(',')) {
            return false;
        }
    }
    false
}

/// Whether `after`, just past a word after `WITH`, goes on as a CTE's name does: `AS`, or a list of
/// column names and `AS`. A `(` alone proves nothing: `RAISERROR(...) WITH LOG (SELECT 1)` is the
/// option and a query in parentheses.
fn names_a_cte(after: &Lexer<'_>) -> bool {
    let mut at = after.clone();
    match at.next() {
        Some(t) if t.is_word("AS") => return true,
        Some(t) if t.kind == Kind::Punct('(') => {}
        _ => return false,
    }
    while at
        .next()
        .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Quoted | Kind::Temp))
    {
        match at.next().map(|t| t.kind) {
            Some(Kind::Punct(',')) => {}
            Some(Kind::Punct(')')) => return at.word_is(0, "AS"),
            _ => return false,
        }
    }
    false
}

/// The tokens of a dotted name (`db..obj` allowed): name parts and dots.
struct Dotted<'a> {
    lex: Lexer<'a>,
    expect_part: bool,
}

impl<'a> Dotted<'a> {
    fn new(at: &Lexer<'a>) -> Self {
        Dotted {
            lex: at.clone(),
            expect_part: true,
        }
    }

    /// The position after the name, as far as it has been read.
    fn rest(&self) -> Lexer<'a> {
        self.lex.clone()
    }
}

impl<'a> Iterator for Dotted<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let mut scan = self.lex.clone();
        let t = scan.next()?;
        match t.kind {
            Kind::Punct('.') => self.expect_part = true,
            Kind::Word | Kind::Quoted | Kind::Temp | Kind::Var if self.expect_part => {
                self.expect_part = false
            }
            _ => return None,
        }
        self.lex = scan;
        Some(t)
    }
}

/// The tokens of a batch, read one at a time. A position in the input is the `Lexer` itself
/// (a reference and two numbers), so the classifier looks ahead by cloning it and reading on
/// from the copy. Nothing is stored per token.
#[derive(Clone)]
struct Lexer<'a> {
    sql: &'a str,
    /// Byte offset where the next token, or the whitespace and comments before it, starts.
    pos: usize,
    /// 1-based line at `pos`.
    line: u32,
    /// What every read is charged to, if anything: once it is spent, the lexer and all its
    /// copies report the end of the input.
    work: Option<&'a Work>,
}

impl<'a> Lexer<'a> {
    /// A lexer that is not charged for its reads: for a single pass over the text.
    fn new(sql: &'a str) -> Self {
        Lexer {
            sql,
            pos: 0,
            line: 1,
            work: None,
        }
    }

    /// A lexer whose reads, and its copies', are charged to `work`.
    fn metered(sql: &'a str, work: &'a Work) -> Self {
        Lexer {
            work: Some(work),
            ..Lexer::new(sql)
        }
    }

    /// The token `n` places on (0 is the next one); the position doesn't move.
    fn ahead(&self, n: usize) -> Option<Token<'a>> {
        self.clone().nth(n)
    }

    /// The position `n` tokens on, or the end of the input if it has fewer.
    fn after(&self, n: usize) -> Lexer<'a> {
        let mut at = self.clone();
        for _ in 0..n {
            if at.next().is_none() {
                break;
            }
        }
        at
    }

    fn kind(&self, n: usize) -> Option<Kind> {
        self.ahead(n).map(|t| t.kind)
    }

    /// The name of the bare word `n` places on, as written.
    fn word(&self, n: usize) -> Option<&'a str> {
        self.ahead(n)
            .filter(|t| t.kind == Kind::Word)
            .map(|t| t.name)
    }

    fn word_is(&self, n: usize, keyword: &str) -> bool {
        self.ahead(n).is_some_and(|t| t.is_word(keyword))
    }

    /// `Token::spells_word`, of the token `n` places on.
    fn spells(&self, n: usize, keyword: &str) -> bool {
        self.ahead(n).is_some_and(|t| t.spells_word(keyword))
    }
}

/// An ASCII byte that continues a name. Beyond ASCII, `word_end` decides.
fn word_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'@' || c == b'#' || c == b'$'
}

/// What the servers read as whitespace beyond ASCII, where they also read every control character
/// and the NUL as whitespace: a keyword next to one of these is that keyword. From parsing every
/// code point with `sys.dm_exec_describe_first_result_set` (SQL Server 2016 SP3 and 2025 gave the
/// same set, DESIGN.md §7). U+200B and U+0085 are here, U+200C, U+200D, U+180E and U+FEFF aren't.
fn is_space(c: char) -> bool {
    matches!(
        c,
        '\u{85}' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200B}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// What the servers take as a currency sign beyond ASCII, from the same parse. Each is a `money`
/// literal by itself or with a number after it, whatever comes next, unlike `$`, which starts a
/// pseudocolumn's name unless a number follows (`$action`, `$DELETE`: error 126).
fn is_currency(c: char) -> bool {
    matches!(
        c,
        '\u{A2}'..='\u{A5}'
            | '\u{9F2}'
            | '\u{9F3}'
            | '\u{E3F}'
            | '\u{17DB}'
            | '\u{20A0}'..='\u{20B1}'
            | '\u{FDFC}'
            | '\u{FE69}'
            | '\u{FF04}'
            | '\u{FFE0}'
            | '\u{FFE1}'
            | '\u{FFE5}'
            | '\u{FFE6}'
    )
}

/// Where the name that goes on from `i` ends. Every other character the servers don't take in a
/// name is a syntax error there, so calling it part of the word hides nothing that would run.
fn word_end(sql: &str, mut i: usize) -> usize {
    let bytes = sql.as_bytes();
    while let Some(&b) = bytes.get(i) {
        if b < 0x80 {
            if !word_char(b) {
                break;
            }
            i += 1;
        } else {
            match sql.get(i..).and_then(|rest| rest.chars().next()) {
                Some(c) if !is_space(c) && !is_currency(c) => i += c.len_utf8(),
                _ => break,
            }
        }
    }
    i
}

fn digits_end(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    i
}

/// Where the digits and decimal point of a number from `i` end.
fn decimal_end(bytes: &[u8], i: usize) -> usize {
    let i = digits_end(bytes, i);
    if bytes.get(i) == Some(&b'.') {
        digits_end(bytes, i + 1)
    } else {
        i
    }
}

/// Where a `money` literal ends, from just past its sign. The servers take spaces (U+0020 only)
/// after the sign, then a `+` or `-`, then a number with no exponent: `$ -1.5EXEC` is a literal
/// and a keyword, and `$1eDELETE` is `$1` with an alias. With neither, the sign is the whole
/// literal. A `+` or `-` is part of it with no number after it: `$--1` is `$-` and `-1`, no comment,
/// and `$---1` is `$-` and a comment.
fn money_end(bytes: &[u8], from: usize) -> usize {
    let mut i = from;
    while bytes.get(i) == Some(&b' ') {
        i += 1;
    }
    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        return decimal_end(bytes, i + 1);
    }
    let end = decimal_end(bytes, i);
    if end == i { from } else { end }
}

/// Where the number from `i` ends. The servers end one at the first byte that can't continue it,
/// so what comes next is a token of its own however close it is: `1DELETE` and `0xINSERT` are a
/// number and a keyword, and `1e` and `1e+5` are whole numbers. An exponent's sign is part of it
/// with no digit after it: `1e--1` is `1e-` and `-1`, no comment. A binary literal goes on past a
/// backslash at a line's end, LF or CRLF with nothing between, so `0xAA\<LF>AWAITFOR` is `0x0AAA`
/// and a keyword, on the next line.
fn number_end(bytes: &[u8], i: usize, line: &mut u32) -> usize {
    if matches!(bytes.get(i..i + 2), Some(b"0x" | b"0X")) {
        let mut i = i + 2;
        loop {
            while bytes.get(i).is_some_and(u8::is_ascii_hexdigit) {
                i += 1;
            }
            i = match bytes.get(i..) {
                Some([b'\\', b'\n', ..]) => i + 2,
                Some([b'\\', b'\r', b'\n', ..]) => i + 3,
                // Part of the literal, which it ends: `0x\<CR>` is `0x`, and a digit after it the
                // next token. A lone CR starts no line (`Lexer::read`).
                Some([b'\\', b'\r', ..]) => return i + 2,
                _ => return i,
            };
            *line += 1;
        }
    }
    let mut i = decimal_end(bytes, i);
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        i = digits_end(bytes, i);
    }
    i
}

/// Where the name, number, `money` literal or space beyond ASCII at `i` ends, for `script::split`,
/// which only has to know whether a `--` after one is a comment. `None` for any other byte. These
/// are `Lexer::read`'s arms: sharing one function cost a run 20% on ASCII text (218 ms against 182 ms
/// on 9.4 MB), so `plain_tokens_end_where_the_lexer_ends_them` holds the two together instead.
pub(crate) fn plain_token_end(line: &str, i: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    match *bytes.get(i)? {
        b'@' | b'#' | b'_' | b'a'..=b'z' | b'A'..=b'Z' => Some(word_end(line, i + 1)),
        b'0'..=b'9' => Some(number_end(bytes, i, &mut 0)),
        b'\\' => Some(money_end(bytes, i + 1)),
        b'$' if bytes
            .get(i + 1)
            .is_some_and(|&n| word_char(n) && !n.is_ascii_digit()) =>
        {
            Some(word_end(line, i + 1))
        }
        b'$' => Some(money_end(bytes, i + 1)),
        c if c >= 0x80 => {
            let c = line.get(i..)?.chars().next()?;
            let i = i + c.len_utf8();
            Some(if is_space(c) {
                i
            } else if is_currency(c) {
                money_end(bytes, i)
            } else {
                word_end(line, i)
            })
        }
        _ => None,
    }
}

impl<'a> Iterator for Lexer<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let Some(work) = self.work else {
            return self.read();
        };
        if work.exceeded() {
            return None;
        }
        let from = self.pos;
        let token = self.read();
        // One unit a read, and one for each 32 bytes it went over (a read that ends the input
        // counts too).
        work.charge(1 + ((self.pos - from) >> 5) as u64, self.line);
        token
    }
}

impl<'a> Lexer<'a> {
    /// The next token, uncharged.
    fn read(&mut self) -> Option<Token<'a>> {
        let sql = self.sql;
        let bytes = sql.as_bytes();
        let mut line = self.line;
        let mut i = self.pos;
        while i < bytes.len() {
            let c = bytes[i];
            let next = bytes.get(i + 1).copied();
            let start = i;
            let start_line = line;
            // Whether a string or quoted name found its closing delimiter.
            let mut closed = true;
            let kind = match c {
                b'\n' => {
                    line += 1;
                    i += 1;
                    continue;
                }
                // Control characters too, VT and NUL among them (`is_space`).
                c if c <= b' ' => {
                    i += 1;
                    continue;
                }
                // A lone CR ends the comment on the servers as well, though it starts no new
                // line in their numbering, so the count above stays with LF.
                b'-' if next == Some(b'-') => {
                    while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                        i += 1;
                    }
                    continue;
                }
                b'/' if next == Some(b'*') => {
                    let mut depth = 1;
                    i += 2;
                    while i < bytes.len() && depth > 0 {
                        match (bytes[i], bytes.get(i + 1).copied()) {
                            (b'*', Some(b'/')) => {
                                depth -= 1;
                                i += 2;
                            }
                            (b'/', Some(b'*')) => {
                                depth += 1;
                                i += 2;
                            }
                            (b'\n', _) => {
                                line += 1;
                                i += 1;
                            }
                            _ => i += 1,
                        }
                    }
                    continue;
                }
                b'\'' => {
                    (i, closed) = skip_quoted(bytes, i + 1, b'\'', &mut line);
                    Kind::Str
                }
                b'N' | b'n' if next == Some(b'\'') => {
                    (i, closed) = skip_quoted(bytes, i + 2, b'\'', &mut line);
                    Kind::Str
                }
                b'[' => {
                    (i, closed) = skip_quoted(bytes, i + 1, b']', &mut line);
                    Kind::Quoted
                }
                b'"' => {
                    (i, closed) = skip_quoted(bytes, i + 1, b'"', &mut line);
                    Kind::Quoted
                }
                b'@' | b'#' => {
                    i = word_end(sql, i + 1);
                    if c == b'@' { Kind::Var } else { Kind::Temp }
                }
                c if c.is_ascii_digit() => {
                    i = number_end(bytes, i, &mut line);
                    Kind::Num
                }
                // `$action`, `$DELETE` and the like go on as a name (error 126 if it is none). `\`
                // is a currency sign to the servers, the yen's in some code pages.
                b'\\' => {
                    i = money_end(bytes, i + 1);
                    Kind::Num
                }
                b'$' if !next.is_some_and(|n| word_char(n) && !n.is_ascii_digit()) => {
                    i = money_end(bytes, i + 1);
                    Kind::Num
                }
                c if word_char(c) => {
                    i = word_end(sql, i + 1);
                    Kind::Word
                }
                c if c >= 0x80 => {
                    let Some(ch) = sql.get(i..).and_then(|rest| rest.chars().next()) else {
                        break;
                    };
                    i += ch.len_utf8();
                    if is_space(ch) {
                        continue;
                    }
                    if is_currency(ch) {
                        i = money_end(bytes, i);
                        Kind::Num
                    } else {
                        i = word_end(sql, i);
                        Kind::Word
                    }
                }
                _ => {
                    // Every byte >= 0x80 went to the arm above, so `c` is ASCII here.
                    i += 1;
                    Kind::Punct(c as char)
                }
            };
            let text = &sql[start..i];
            let name = match kind {
                Kind::Word | Kind::Var | Kind::Temp => text,
                // Both delimiters are single ASCII bytes, so these slices fall on char
                // boundaries.
                Kind::Quoted if closed => &text[1..text.len() - 1],
                Kind::Quoted => &text[1..],
                _ => "",
            };
            self.pos = i;
            self.line = line;
            return Some(Token {
                kind,
                text,
                name,
                line: start_line,
            });
        }
        self.pos = i;
        self.line = line;
        None
    }
}

/// Returns the index just past the closing quote (doubled quotes are escapes), and whether
/// the closing quote was found before the end of the input.
fn skip_quoted(bytes: &[u8], mut i: usize, close: u8, line: &mut u32) -> (usize, bool) {
    while i < bytes.len() {
        match bytes[i] {
            b if b == close => {
                if bytes.get(i + 1) == Some(&close) {
                    i += 2;
                    continue;
                }
                return (i + 1, true);
            }
            b'\n' => *line += 1,
            _ => {}
        }
        i += 1;
    }
    (bytes.len(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ_ONLY: Policy = Policy {
        writes: false,
        compile_only: false,
        reused_session: false,
        lock_timeout: 10,
        snapshot: false,
    };

    fn allowed(sql: &str) {
        assert_eq!(check(sql, READ_ONLY), Ok(()), "should be allowed: {sql}");
    }

    fn blocked(sql: &str) -> Blocked {
        check(sql, READ_ONLY).expect_err(&format!("should be blocked: {sql}"))
    }

    #[test]
    fn reads_are_allowed() {
        allowed("SELECT TOP 5 * FROM dbo.Orders WHERE Status = 'DELETE' ORDER BY 1");
        allowed("WITH c AS (SELECT 1 AS x) SELECT x FROM c");
        allowed("DECLARE @n int = 1; SET @n += 1; PRINT @n; IF @n > 1 BEGIN SELECT @n END");
        allowed(
            "SELECT user_updates, delete_referential_action, [Update] FROM sys.dm_db_index_usage_stats",
        );
        allowed("-- UPDATE dbo.T\n/* DELETE /* nested */ FROM x */ SELECT 1");
        allowed("SET NOCOUNT ON; SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; SELECT 1");
        allowed("USE master; SELECT name FROM sys.databases");
        allowed("BEGIN TRY SELECT 1/0 END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH");
        allowed("SELECT * FROM t FOR JSON PATH");
        allowed("DBCC SHOW_STATISTICS ('dbo.T', IX_T)");
    }

    #[test]
    fn scratch_writes_are_allowed() {
        allowed(
            "CREATE TABLE #t (id int); INSERT INTO #t VALUES (1); UPDATE #t SET id = 2; DELETE FROM #t; DROP TABLE #t",
        );
        allowed(
            "DECLARE @t TABLE (id int); INSERT @t SELECT 1; UPDATE TOP (1) @t SET id = 3; DELETE @t",
        );
        allowed(
            "SELECT name INTO #names FROM sys.objects; TRUNCATE TABLE #names; DROP TABLE IF EXISTS #a, #b",
        );
        allowed("CREATE NONCLUSTERED INDEX ix ON #t (id); ALTER TABLE #t ADD x int");
        allowed("INSERT INTO #who EXEC sp_who2");
        allowed(
            "DECLARE c CURSOR FOR SELECT 1; OPEN c; FETCH NEXT FROM c INTO @x; CLOSE c; DEALLOCATE c",
        );
    }

    #[test]
    fn procedures() {
        allowed("EXEC sp_help 'dbo.Orders'");
        allowed("EXECUTE master.dbo.sp_who2");
        allowed("EXEC @rc = sys.sp_helptext N'dbo.v'");
        allowed("sp_who2");
        allowed("[sys].[sp_columns] 'Orders'");
        allowed("label: SELECT 1");
        assert_eq!(
            blocked("EXEC dbo.PurgeOrders").reason,
            "EXEC dbo.PurgeOrders isn't on sqlh's list of read-only procedures, so sqlh can't \
             tell what it does"
        );
        assert!(blocked("dbo.PurgeOrders 5").reason.starts_with(
            "dbo.PurgeOrders starts the batch, so SQL Server would run it as a stored procedure"
        ));
        assert!(blocked("SELEC 1").reason.contains("(a typo?)"));
        blocked("EXEC ('DELETE FROM t')");
        blocked("EXEC @proc");
        blocked("EXEC sp_executesql N'SELECT 1'");
        blocked("EXECUTE AS CALLER");
        blocked("EXEC sp_spaceused @updateusage = 'true'");
        blocked("EXEC xp_cmdshell 'dir'");
    }

    #[test]
    fn writes_are_blocked() {
        let b = blocked("SELECT 1\nUPDATE dbo.Orders SET x = 1");
        assert_eq!(
            b,
            Blocked {
                line: 2,
                reason: "UPDATE dbo.Orders would write".into(),
                advice: WRITE_ADVICE.into(),
                lifted_by_write: true,
                instead: None,
            }
        );
        assert_eq!(
            blocked("insert into [dbo].[T] values (1)").reason,
            "INSERT [dbo].[T] would write"
        );
        assert_eq!(
            blocked("SELECT * INTO dbo.Copy FROM t").reason,
            "INTO dbo.Copy would write"
        );
        blocked("WITH c AS (SELECT * FROM t) DELETE FROM c");
        blocked("DELETE t FROM dbo.T t JOIN #x ON 1 = 1");
        blocked("MERGE #t AS t USING s ON 1 = 0 WHEN NOT MATCHED THEN INSERT VALUES (1);");
        blocked("TRUNCATE TABLE dbo.T");
        blocked("CREATE PROCEDURE p AS SELECT 1");
        blocked("CREATE INDEX ix ON dbo.T (a)");
        blocked("ALTER DATABASE x SET OFFLINE");
        blocked("DROP TABLE #a, dbo.b");
        blocked("DROP VIEW v");
        blocked("UPDATE STATISTICS dbo.T");
        blocked("DBCC FREEPROCCACHE");
        blocked("SELECT * FROM OPENQUERY(srv, 'SELECT 1')");
        blocked("WAITFOR DELAY '00:00:10'");
        blocked("GRANT SELECT ON t TO u");
    }

    #[test]
    fn transaction_control_is_blocked() {
        blocked("BEGIN TRAN; SELECT 1");
        blocked("BEGIN TRANSACTION x");
        blocked("COMMIT");
        blocked("ROLLBACK TRANSACTION");
        blocked("SAVE TRAN s");
    }

    #[test]
    fn strings_and_quoted_names_hide_keywords() {
        allowed("SELECT 'UPDATE dbo.T SET x = 1', N'EXEC x', [DROP], \"DELETE\" FROM t");
        allowed("SELECT 'it''s; DELETE FROM t' AS s");
        let b = blocked("SELECT 'a\nb'\nDELETE FROM t");
        assert_eq!(b.line, 3);
    }

    #[test]
    fn blanket_word_mentions_brackets() {
        let b = blocked("SELECT Send FROM t");
        assert!(b.reason.contains("[Send]"), "{}", b.reason);
    }

    // F03: side effects a rollback can't undo, and procedures that aren't what they seem.
    #[test]
    fn sequences_are_blocked() {
        let b = blocked("SELECT NEXT VALUE FOR dbo.OrderSeq");
        assert!(
            b.reason.contains("dbo.OrderSeq") && b.reason.contains("rollback can't undo"),
            "{}",
            b.reason
        );
        blocked("DECLARE @n bigint = NEXT VALUE FOR s;");
        allowed("FETCH NEXT FROM c INTO @x");
    }

    // A `#` name with a dot after it is a database, a schema or a linked server to the servers
    // (2702, 3701, 208, 1088, 7202, each with this statement's name in it), so a write there
    // reached them, and a `DROP TABLE` list's later names went unread.
    #[test]
    fn a_dot_after_a_temp_name_makes_it_no_temp_table() {
        for (sql, what) in [
            ("DROP TABLE #x.dbo.t", "DROP TABLE #x.dbo.t"),
            ("DROP TABLE #x.t", "DROP TABLE #x.t"),
            ("DROP TABLE IF EXISTS #x.dbo.t", "DROP TABLE #x.dbo.t"),
            ("DROP TABLE #a.b, dbo.t", "DROP TABLE #a.b"),
            ("DROP TABLE IF EXISTS #a.b, dbo.t", "DROP TABLE #a.b"),
            ("DROP TABLE #t.[b], [dbo].[t]", "DROP TABLE #t.[b]"),
            ("DROP TABLE #t /*c*/ . /*c*/ b , dbo.t", "DROP TABLE #t.b"),
            ("DROP TABLE #a.b.c, dbo.t", "DROP TABLE #a.b.c"),
            ("DROP TABLE #a..b, dbo.t", "DROP TABLE #a..b"),
            ("DROP TABLE #t, #u.v, dbo.t", "DROP TABLE #u.v"),
            ("DROP TABLE #t, dbo.t", "DROP TABLE dbo.t"),
            ("DELETE #x.dbo.t", "DELETE #x.dbo.t"),
            ("DELETE FROM #x.dbo.t", "DELETE #x.dbo.t"),
            ("DELETE TOP (1) FROM #x.dbo.t", "DELETE #x.dbo.t"),
            ("DELETE #x.a.b.c", "DELETE #x.a.b.c"),
            ("UPDATE #x.dbo.t SET a = 1", "UPDATE #x.dbo.t"),
            ("UPDATE TOP (1) #x.dbo.t SET a = 1", "UPDATE #x.dbo.t"),
            ("INSERT #x.dbo.t VALUES (1)", "INSERT #x.dbo.t"),
            ("INSERT INTO #x..t VALUES (1)", "INSERT #x..t"),
            ("INSERT TOP (1) INTO #x.dbo.t VALUES (1)", "INSERT #x.dbo.t"),
            ("TRUNCATE TABLE #x.dbo.t", "TRUNCATE TABLE #x.dbo.t"),
            ("CREATE TABLE #x.dbo.t (a int)", "CREATE TABLE #x.dbo.t"),
            ("ALTER TABLE #x.dbo.t ADD b int", "ALTER TABLE #x.dbo.t"),
            ("SELECT 1 AS a INTO #x.dbo.t", "INTO #x.dbo.t"),
            ("CREATE INDEX i ON #x.dbo.t (a)", "CREATE INDEX #x.dbo.t"),
            ("INSERT #t OUTPUT inserted.a INTO #x.dbo.t", "INTO #x.dbo.t"),
            ("DELETE @x.dbo.t", "DELETE @x.dbo.t"),
        ] {
            assert_eq!(blocked(sql).reason, format!("{what} would write"), "{sql}");
        }
        allowed("DROP TABLE #a, #b, @c");
        allowed("INSERT #t OUTPUT inserted.a INTO @u VALUES (1)");
        allowed("UPDATE #t SET x.modify('delete /a')");
        allowed("FETCH NEXT FROM c INTO @a, @b");
    }

    #[test]
    fn a_temp_table_written_another_way_is_told_how_to_write_it() {
        for (sql, what, write) in [
            ("INSERT [#t] VALUES (1)", "INSERT [#t]", "#t"),
            ("INSERT INTO \"#t\" VALUES (1)", "INSERT \"#t\"", "#t"),
            ("DELETE [#t]", "DELETE [#t]", "#t"),
            ("UPDATE [#t] SET a = 1", "UPDATE [#t]", "#t"),
            ("CREATE TABLE [#t] (a int)", "CREATE TABLE [#t]", "#t"),
            ("SELECT 1 AS a INTO [#t]", "INTO [#t]", "#t"),
            ("DROP TABLE [#t]", "DROP TABLE [#t]", "#t"),
            ("DROP TABLE #a, [#t]", "DROP TABLE [#t]", "#t"),
            ("TRUNCATE TABLE [#t]", "TRUNCATE TABLE [#t]", "#t"),
            ("DROP TABLE tempdb..#t", "DROP TABLE tempdb..#t", "#t"),
            ("INSERT tempdb..#t VALUES (1)", "INSERT tempdb..#t", "#t"),
            ("DELETE TEMPDB.dbo.[#t]", "DELETE TEMPDB.dbo.[#t]", "#t"),
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                format!("{what} isn't read as a temp table: only the bare name is"),
                "{sql}"
            );
            assert_eq!(
                b.advice,
                format!(
                    "Write it as {write}, or rerun with --allow-write if the write is intended"
                ),
                "{sql}"
            );
            assert_eq!(
                b.advice_for(Some(&WritesOff::Mcp)),
                format!("Write it as {write}; sqlh mcp is read-only"),
                "{sql}"
            );
        }
        for sql in ["DELETE [##t]", "DROP TABLE tempdb..##t"] {
            assert!(blocked(sql).reason.contains("global temp table"), "{sql}");
        }
        // Not a temp table, or no way to write it bare, or somewhere else: the plain refusal.
        for sql in [
            "DELETE [t]",
            "DELETE [#a b]",
            "DELETE [#t\u{E9}]",
            "DELETE dbo.[#t]",
            "DELETE sales..#t",
            "DELETE lnk.tempdb.dbo.#t",
            "DELETE tempdb.#t",
        ] {
            assert_eq!(blocked(sql).advice, WRITE_ADVICE, "{sql}");
        }
    }

    // Each of these parses, on both servers, and a TOP's PERCENT is reserved.
    #[test]
    fn a_top_clauses_percent_is_no_target() {
        allowed("DELETE TOP (10) PERCENT FROM #t");
        allowed("DELETE TOP (10) PERCENT #t");
        allowed("UPDATE TOP (1) PERCENT #t SET a = 1");
        allowed("INSERT TOP (1) PERCENT INTO #t SELECT 1");
        allowed("INSERT TOP (1) percent #t SELECT 1");
        for (sql, what) in [
            ("DELETE TOP (10) PERCENT FROM dbo.T", "DELETE dbo.T"),
            ("DELETE TOP (10) PERCENT dbo.T", "DELETE dbo.T"),
            ("UPDATE TOP (1) PERCENT dbo.T SET a = 1", "UPDATE dbo.T"),
            ("INSERT TOP (1) PERCENT INTO dbo.T SELECT 1", "INSERT dbo.T"),
            ("DELETE TOP (10) [PERCENT]", "DELETE [PERCENT]"),
            (
                "DELETE TOP (10) PERCENT\u{218} FROM #t",
                "DELETE PERCENT\u{218}",
            ),
            ("DELETE TOP (10) PERCENT", "DELETE ?"),
        ] {
            assert_eq!(blocked(sql).reason, format!("{what} would write"), "{sql}");
        }
    }

    #[test]
    fn a_switch_from_a_temp_table_goes_to_a_scratch_table_only() {
        allowed("ALTER TABLE #t SWITCH TO #u");
        allowed("ALTER TABLE #t SWITCH TO #u PARTITION 1");
        allowed("ALTER TABLE #t SWITCH PARTITION 1 TO #u");
        allowed("ALTER TABLE #t SWITCH PARTITION $PARTITION.f(1) TO #u");
        allowed("ALTER TABLE #t ADD switch int");
        allowed("ALTER TABLE #t ADD a int; SELECT 1 AS x");
        for (sql, what) in [
            (
                "ALTER TABLE #t SWITCH TO dbo.T",
                "ALTER TABLE ... SWITCH TO dbo.T",
            ),
            (
                "ALTER TABLE #t SWITCH TO #x.dbo.T",
                "ALTER TABLE ... SWITCH TO #x.dbo.T",
            ),
            (
                "ALTER TABLE #t switch /*c*/ to T",
                "ALTER TABLE ... SWITCH TO T",
            ),
            // By the comparison, as the servers read the word.
            (
                "ALTER TABLE #t SW\u{218}ITCH TO dbo.T",
                "ALTER TABLE ... SWITCH TO dbo.T",
            ),
            (
                "ALTER TABLE #t SWITCH PARTITION 1 TO dbo.T",
                "ALTER TABLE ... SWITCH TO dbo.T",
            ),
            ("ALTER TABLE #t SWITCH", "ALTER TABLE ... SWITCH"),
            (
                "ALTER TABLE #t SWITCH TO\u{218} dbo.T",
                "ALTER TABLE ... SWITCH",
            ),
        ] {
            assert_eq!(blocked(sql).reason, format!("{what} would write"), "{sql}");
        }
        let long = format!("ALTER TABLE #t SWITCH PARTITION {} TO #u", "1 + ".repeat(8));
        assert_eq!(blocked(&long).reason, "ALTER TABLE ... SWITCH would write");
    }

    #[test]
    fn raiserror_with_log_is_refused_and_a_cte_called_log_is_not() {
        for sql in [
            "RAISERROR('x', 1, 1) WITH LOG",
            "raiserror('x', 1, 1) with log",
            "IF 1=0 RAISERROR('x', 1, 1) WITH LOG",
            "RAISERROR(N'x', 1, 1) WITH LOG, NOWAIT",
            "RAISERROR('x', 1, 1) WITH NOWAIT, LOG",
            "RAISERROR('x', 1, 1) WITH SETERROR, LOG, NOWAIT",
            "RAISERROR('x', 1, 1) WITH NOWAIT, NOWAIT, SETERROR, LOG",
            "RAISERROR('x', 20, 1) /*c*/ WITH /*c*/ LOG",
            // A query in parentheses comes after the option, with no `;`.
            "RAISERROR('x', 1, 1) WITH LOG (SELECT 1)",
            "RAISERROR('x', 1, 1) WITH LOG (SELECT a) AS",
            // Each parses on both servers: the options go by the comparison.
            "RAISERROR('x', 1, 1) WITH LOG\u{218}",
            "RAISERROR('x', 1, 1) WITH LO\u{200D}G",
            "RAISERROR('x', 1, 1) WITH \u{29F}OG",
            "RAISERROR('x', 1, 1) WITH NOWAIT\u{218}, LOG",
            "RAISERROR('x', 1, 1) WITH SETERROR\u{218}, LOG",
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                "RAISERROR ... WITH LOG writes to the error log, which a rollback can't undo",
                "{sql}"
            );
            assert_eq!(
                b.advice,
                "Leave WITH LOG out, or rerun with --allow-write if the write is intended"
            );
        }
        for sql in [
            "RAISERROR('x', 1, 1)",
            "RAISERROR('x', 1, 1) WITH NOWAIT",
            "RAISERROR('x', 1, 1) WITH SETERROR, NOWAIT",
            "WITH log AS (SELECT 1 AS a) SELECT a FROM log",
            "WITH LOG\u{218} AS (SELECT 1 AS a) SELECT 1 AS b",
            "WITH log (a) AS (SELECT 1) SELECT a FROM log",
            "WITH log (a, [b]) AS (SELECT 1, 2) SELECT a FROM log",
            "WITH log (#a) AS (SELECT 1) SELECT * FROM log",
            "WITH nowait AS (SELECT 1 AS a), log AS (SELECT 2 AS b) SELECT a FROM nowait",
            "WITH c AS (SELECT 1 AS a) SELECT a FROM c",
            "SELECT LOG(2.0) AS a FROM sys.objects WITH (NOLOCK)",
            "SELECT 1 AS a FROM sys.objects WITH (NOLOCK)",
            "SELECT a FROM t GROUP BY a WITH ROLLUP",
            "SELECT 1 AS [WITH], 2 AS log",
            "SELECT 1 AS [WITH] -- WITH LOG",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn raiserror_raises_only_a_quoted_message() {
        for (sql, line) in [
            ("RAISERROR(14152, 10, 1)", 1),
            ("raiserror(14152, 10, 1)", 1),
            ("RAISERROR (50001, 16, 1)", 1),
            ("RAISERROR /*c*/ ( -- c\n 14152, 10, 1)", 1),
            ("RAISERROR(@n, 16, 1)", 1),
            // A variable holding the text is refused too: the guard doesn't read its type.
            ("RAISERROR(@msg, 16, 1)", 1),
            ("RAISERROR(@@ERROR, 16, 1)", 1),
            ("RAISERROR(+14152, 10, 1)", 1),
            ("RAISERROR(-1, 10, 1)", 1),
            ("RAISERROR((14152), 10, 1)", 1),
            ("RAISERROR(('x'), 10, 1)", 1),
            ("RAISERROR(0x3796, 10, 1)", 1),
            ("RAISERROR($14152, 10, 1)", 1),
            // The form SQL Server 2012 dropped.
            ("RAISERROR 14152 'x'", 1),
            ("RAISERROR", 1),
            ("RAISERROR(", 1),
            ("IF 1=0 RAISERROR(14152, 10, 1)", 1),
            (
                "BEGIN TRY SELECT 1 END TRY BEGIN CATCH RAISERROR(@n, 16, 1) END CATCH",
                1,
            ),
            ("SELECT 1 AS a\nRAISERROR(14152, 10, 1) WITH LOG", 2),
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                "RAISERROR with a message number, or a variable that can hold one, can write to \
                 the error log, which a rollback can't undo",
                "{sql}"
            );
            assert_eq!(b.line, line, "{sql}");
            assert_eq!(
                b.advice,
                "Quote the message instead, as in RAISERROR('%s', 16, 1, @msg), or rerun with \
                 --allow-write to run it as written"
            );
            assert!(b.lifted_by_write);
        }
        let under_check = Policy {
            compile_only: true,
            ..READ_ONLY
        };
        assert_eq!(
            check("RAISERROR(14152, 10, 1)", under_check)
                .unwrap_err()
                .advice,
            "Quote the message instead, as in RAISERROR('%s', 16, 1, @msg), or rerun with \
             --allow-write to compile it as written"
        );
        for sql in [
            "RAISERROR('x', 16, 1)",
            "RAISERROR(N'x', 16, 1)",
            "raiserror(n'x', 16, 1)",
            "RAISERROR('%s', 16, 1, @msg)",
            "RAISERROR('%d', 10, 1, 14152)",
            "RAISERROR('14152', 10, 1)",
            "RAISERROR ( /*c*/ 'x', 10, 1) WITH NOWAIT",
            "SELECT 1 AS [RAISERROR]",
            "THROW 51000, 'x', 1",
            "SELECT text FROM sys.messages WHERE message_id = 14152",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn a_temp_like_name_is_refused_where_it_can_only_be_an_alias_or_a_cte() {
        for (sql, shown, line) in [
            ("WITH #c AS (SELECT * FROM dbo.T) DELETE FROM #c", "#c", 1),
            (
                "WITH #c (a) AS (SELECT a FROM dbo.T) DELETE FROM #c",
                "#c",
                1,
            ),
            (
                "WITH [#c] AS (SELECT * FROM dbo.T) DELETE FROM #c",
                "[#c]",
                1,
            ),
            (
                "WITH c AS (SELECT 1 AS a), #d AS (SELECT * FROM dbo.T) DELETE FROM #d",
                "#d",
                1,
            ),
            (
                "WITH c AS (SELECT 1 AS a), [#d] (a, b) AS (SELECT a, b FROM dbo.T) DELETE #d",
                "[#d]",
                1,
            ),
            (
                "UPDATE #d SET a = 2 FROM (SELECT a FROM dbo.T) AS #d",
                "#d",
                1,
            ),
            ("UPDATE #d SET a = 2 FROM (SELECT a FROM dbo.T) #d", "#d", 1),
            ("UPDATE #o SET a = 1 FROM dbo.Orders AS #o", "#o", 1),
            ("UPDATE #o SET a = 1 FROM dbo.Orders #o", "#o", 1),
            ("UPDATE #o SET a = 1 FROM dbo.Orders ##o", "##o", 1),
            ("UPDATE #o SET a = 1 FROM dbo.Orders AS [#o]", "[#o]", 1),
            ("UPDATE #o SET a = 1 FROM dbo.Orders AS \"#o\"", "\"#o\"", 1),
            // Each binds a bare `#o` on both servers: the comparison pads, ignores and folds.
            ("UPDATE #o SET a = 1 FROM dbo.Orders [#o ]", "[#o ]", 1),
            (
                "UPDATE #o SET a = 1 FROM dbo.Orders AS [\u{200D}#o]",
                "[\u{200D}#o]",
                1,
            ),
            (
                "UPDATE #o SET a = 1 FROM dbo.Orders AS [\u{FF03}o]",
                "[\u{FF03}o]",
                1,
            ),
            (
                "UPDATE #o SET a = 1 FROM dbo.Orders AS [\u{3400}\u{FF03}o]",
                "[\u{3400}\u{FF03}o]",
                1,
            ),
            ("DELETE #o FROM dbo.Orders #o", "#o", 1),
            ("DELETE #o FROM #t JOIN dbo.Orders #o ON 1 = 1", "#o", 1),
            ("DELETE TOP (1) #o FROM dbo.Orders AS #o", "#o", 1),
            (
                "UPDATE #x SET a = 1 FROM dbo.T AS t CROSS APPLY (SELECT a FROM dbo.U) #x",
                "#x",
                1,
            ),
            ("UPDATE #j SET a = 1 FROM OPENJSON(N'[]') #j", "#j", 1),
            ("SELECT * FROM #t #o", "#o", 1),
            ("SELECT * FROM dbo.T AS #o", "#o", 1),
            ("SELECT * FROM dbo.T /*c*/ #o -- c", "#o", 1),
            // A column's alias too: there's no telling it from a table's without a parse.
            ("SELECT 1 AS #a", "#a", 1),
            ("SELECT a #b FROM t", "#b", 1),
            (
                "SELECT 1 AS a\nUPDATE #o SET a = 1 FROM dbo.Orders AS #o",
                "#o",
                2,
            ),
            // The servers' error 102: `[IDENTITY_INSERT]` is a name, not the keyword.
            ("SET [IDENTITY_INSERT] #t ON", "#t", 1),
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                format!(
                    "{shown} here isn't a temp table but an alias or a common table expression's \
                     name, through which a write would reach the table behind it"
                ),
                "{sql}"
            );
            assert_eq!(b.line, line, "{sql}");
            assert_eq!(
                b.advice,
                "Name it without the #, or rerun with --allow-write to run it as written"
            );
        }
        for sql in [
            "SELECT a FROM #t",
            "SELECT #t.a FROM #t",
            "SELECT * FROM #a JOIN #b ON #a.x = #b.y",
            "SELECT * FROM #a, #b",
            "SELECT * FROM #a, #b AS b",
            "SELECT * FROM #a, #b (NOLOCK)",
            "SELECT * FROM #a AS a WHERE a.x = 1",
            "SELECT * FROM [#t]",
            "SELECT * FROM tempdb..#t",
            "SELECT * FROM tempdb.dbo.#t",
            "INSERT INTO #t SELECT 1",
            "INSERT #t SELECT 1",
            "INSERT #t (a) VALUES (1)",
            "SELECT 1 AS a INTO #t",
            "UPDATE #t SET a = 1",
            "UPDATE #t SET #t.a = s.a FROM #t JOIN dbo.S AS s ON s.a = #t.a",
            "DELETE FROM #t",
            "DELETE #t",
            "DELETE #t OUTPUT deleted.a INTO #u",
            "DELETE TOP (1) #t",
            "DELETE TOP (10) PERCENT #t",
            "UPDATE TOP (1) #t SET a = 1",
            "INSERT TOP (1) #t SELECT 1",
            "CREATE TABLE #t (a int, b int REFERENCES #u (b))",
            "CREATE INDEX i ON #t (a)",
            "DROP TABLE #a, #b",
            "DROP TABLE IF EXISTS #t",
            "TRUNCATE TABLE #t",
            "ALTER TABLE #t SWITCH TO #u",
            "SET IDENTITY_INSERT #t ON",
            "WITH c AS (SELECT a FROM #t) SELECT a FROM c",
            "WITH c (a, #b) AS (SELECT 1, 2) SELECT a FROM c",
            "INSERT INTO #t SELECT a FROM (SELECT 1 AS a) AS d",
            "SELECT 1 AS x\n#a: SELECT 2 AS y\nGOTO #a",
            "SELECT [\u{C4}nderung] FROM t AS [\u{9867}\u{5BA2}]",
            "SELECT 1 AS [Gr\u{F6}\u{DF}e], 2 AS [a#b]",
            "SELECT OBJECT_ID(N'tempdb..#t') AS id",
        ] {
            allowed(sql);
        }
        // The shapes that look ahead from a name stay within the budget of 3 units a byte.
        let n = 100_000;
        for (unit, most) in [
            ("FROM #a, #b AS b ", 1.2),
            ("FROM #a, #b (x) ", 1.6),
            ("SELECT #a /**/ .x ", 1.6),
            ("SELECT #a\u{A0}.x ", 1.6),
            ("FROM #a, #b, ", 1.2),
        ] {
            let sql = format!("SELECT 1 AS a {}", unit.repeat(n));
            assert_eq!(
                check(&sql, READ_ONLY).map_err(|b| b.reason),
                Ok(()),
                "{unit:?}"
            );
            let cost = work_of(&sql) as f64 / sql.len() as f64;
            assert!(cost < most, "{unit:?}: {cost}");
        }
    }

    #[test]
    fn with_log_stays_linear() {
        let n = 200_000;
        allowed(&format!(
            "RAISERROR('x', 1, 1) WITH {}NOWAIT",
            "NOWAIT, ".repeat(n)
        ));
        allowed(&"WITH log (a) AS ".repeat(n));
        allowed(&format!(
            "WITH log ({}a) AS (SELECT 1) SELECT 1",
            "a, ".repeat(n)
        ));
        allowed(&"WITH NOWAIT, ".repeat(n));
    }

    #[test]
    fn the_merge_hints_are_reads_and_the_statement_is_not() {
        for sql in [
            "SELECT 1 FROM a JOIN b ON 1 = 1 OPTION (MERGE JOIN)",
            "SELECT 1 FROM a INNER MERGE JOIN b ON 1 = 1",
            "SELECT 1 FROM a LEFT OUTER MERGE JOIN b ON 1 = 1",
            "SELECT 1 FROM a FULL merge join b ON 1 = 1",
            "SELECT 1 FROM a RIGHT MERGE /*c*/ JOIN b ON 1 = 1",
            "SELECT 1 AS a UNION SELECT 2 OPTION (MERGE UNION)",
            "SELECT 1 AS a UNION SELECT 2 OPTION (HASH JOIN, MERGE UNION, MERGE JOIN)",
            // Both servers read this as the hint, by the comparison.
            "SELECT 1 FROM a INNER MERGE\u{218} JOIN b ON 1 = 1",
        ] {
            allowed(sql);
        }
        for sql in [
            "MERGE dbo.T USING s ON 1 = 0 WHEN NOT MATCHED THEN INSERT VALUES (1);",
            "MERGE TOP (1) dbo.T USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
            // The name is quoted, or is no reserved word: each parses as the statement.
            "MERGE [JOIN] USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
            "MERGE \"UNION\" USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
            "MERGE JOIN\u{218} USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
            "MERGE UNION\u{218} USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
            "SELECT merge FROM t",
            "SELECT 1 AS merge",
        ] {
            assert!(
                blocked(sql).reason.starts_with("MERGE is not allowed"),
                "{sql}"
            );
        }
        // A hint in a statement of its own isn't a second statement that could be cancelled unseen.
        assert!(!several_outputs(
            "SELECT 1 FROM a INNER MERGE JOIN b ON 1 = 1"
        ));
        assert!(!several_outputs("SELECT 1 AS a OPTION (MERGE JOIN)"));
        assert!(several_outputs(
            "SELECT 1 AS a; MERGE dbo.T USING s ON 1 = 0"
        ));
        assert!(several_outputs(
            "SELECT 1 AS a; MERGE [JOIN] USING s ON 1 = 0"
        ));
        assert!(uncommitted_reads("SELECT 1 FROM a INNER MERGE JOIN b (NOLOCK) ON 1 = 1").nolock);
    }

    #[test]
    fn a_cursor_for_update_is_refused_for_what_it_is() {
        for sql in [
            "DECLARE c CURSOR FOR SELECT name FROM sys.objects FOR UPDATE",
            "DECLARE c CURSOR FOR SELECT name FROM sys.objects for update OF name",
            "DECLARE c CURSOR FOR SELECT name FROM sys.objects FOR /*c*/ UPDATE; DEALLOCATE c",
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason, "FOR UPDATE declares a cursor to write through",
                "{sql}"
            );
            assert_eq!(
                b.advice,
                "Leave FOR UPDATE out to only read, or rerun with --allow-write if the write is \
                 intended"
            );
        }
        allowed("DECLARE c CURSOR FOR SELECT name FROM sys.objects; DEALLOCATE c");
        allowed("DECLARE c CURSOR FOR SELECT name FROM sys.objects FOR READ ONLY");
        assert_eq!(
            blocked("CREATE TRIGGER x ON t FOR UPDATE AS SELECT 1").reason,
            "CREATE TRIGGER would write"
        );
    }

    #[test]
    fn lineno_starts_no_call() {
        allowed("LINENO 5");
        allowed("lineno 5 SELECT 1 AS a");
        allowed("SELECT 1 AS a; LINENO 5");
        assert!(!several_outputs("LINENO 5 SELECT 1 AS a"));
        // `LINENO 5 sys.sp_who` is error 102 on both servers, so nothing comes in by it.
        assert_eq!(
            blocked("LINENO 5 DELETE dbo.T").reason,
            "DELETE dbo.T would write"
        );
    }

    #[test]
    fn a_refusal_cuts_a_name_that_cant_be_real() {
        let x = |n: usize| "x".repeat(n);
        let cut = |n: usize| format!("{}…[+{n}]", x(130));
        for (sql, reason) in [
            (
                format!("DELETE {}", x(130)),
                format!("DELETE {} would write", x(130)),
            ),
            (
                format!("DELETE {}", x(131)),
                format!("DELETE {} would write", cut(1)),
            ),
            (
                format!("DELETE [{}]", x(5_000_000)),
                format!("DELETE [{}…[+4999872] would write", x(129)),
            ),
            (
                format!("{} 1", x(5_000_000)),
                format!(
                    "{} starts the batch, so SQL Server would run it as a stored procedure (a \
                     typo?); it isn't on sqlh's list of read-only procedures",
                    cut(4_999_870)
                ),
            ),
            (
                format!("EXEC {}", x(500)),
                format!(
                    "EXEC {} isn't on sqlh's list of read-only procedures, so sqlh can't tell \
                     what it does",
                    cut(370)
                ),
            ),
            (
                format!("DELETE ##{}", x(500)),
                format!(
                    "DELETE ##{}…[+372] would write to a global temp table, which other sessions \
                     share",
                    x(128)
                ),
            ),
            (
                format!("DBCC {}", x(500)),
                format!(
                    "DBCC {}…[+370] isn't on sqlh's list of read-only DBCC commands",
                    "X".repeat(130)
                ),
            ),
            (
                format!("DBCC [{}]", x(500)),
                format!(
                    "DBCC [{}…[+372] isn't on sqlh's list of read-only DBCC commands",
                    x(129)
                ),
            ),
            (
                format!("SELECT NEXT VALUE FOR {}", x(500)),
                format!(
                    "NEXT VALUE FOR {} advances a sequence, which a rollback can't undo",
                    cut(370)
                ),
            ),
            // A character is cut whole, however many bytes it has.
            (
                format!("DELETE {}", "日".repeat(131)),
                format!("DELETE {}…[+1] would write", "日".repeat(130)),
            ),
        ] {
            assert_eq!(blocked(&sql).reason, reason);
        }
        // Past the four parts a name can have, what is left is counted.
        assert_eq!(
            blocked("DELETE a.b.c.d.e.f").reason,
            "DELETE a.b.c.d…[+4] would write"
        );
    }

    #[test]
    fn a_byte_order_mark_in_a_refusal_can_be_seen() {
        let b = blocked("\u{FEFF}SELECT 1 AS a");
        assert_eq!(
            b.reason,
            "<U+FEFF>SELECT starts the batch: U+FEFF is a byte order mark, which SQL Server \
             doesn't read as whitespace, so it would run this as a stored procedure"
        );
        assert_eq!(b.advice, "Remove the mark");
        assert_eq!(
            b.advice_for(Some(&WritesOff::Mcp)),
            "Remove the mark; sqlh mcp is read-only"
        );
        assert!(
            blocked("\u{FEFF}\nSELECT 1")
                .reason
                .starts_with("<U+FEFF> starts the batch: U+FEFF is"),
        );
        assert!(
            blocked("sp_\u{FEFF}who")
                .reason
                .starts_with("sp_<U+FEFF>who starts the batch: U+FEFF is"),
        );
        for (sql, reason) in [
            (
                "EXEC \u{FEFF}sp_who",
                "EXEC <U+FEFF>sp_who isn't on sqlh's list of read-only procedures, so sqlh can't \
                 tell what it does",
            ),
            ("DELETE \u{FEFF}t", "DELETE <U+FEFF>t would write"),
            (
                "DBCC FOO\u{FEFF}",
                "DBCC FOO<U+FEFF> isn't on sqlh's list of read-only DBCC commands",
            ),
            (
                "SELECT 1 a; SEND\u{FEFF} ON x",
                "SEND is not allowed in read-only mode (if it is a column name, write it as \
                 [SEND<U+FEFF>])",
            ),
        ] {
            assert_eq!(blocked(sql).reason, reason);
        }
        assert!(blocked("DELETE ##x\u{FEFF}").reason.contains("##x<U+FEFF>"));
        assert!(!blocked("SELEC 1").reason.contains("U+FEFF"));
    }

    #[test]
    fn global_temp_tables_are_blocked() {
        for sql in [
            "INSERT INTO ##shared VALUES (1)",
            "UPDATE ##shared SET x = 1",
            "DELETE FROM ##shared",
            "SELECT 1 AS x INTO ##shared",
            "CREATE TABLE ##shared (x int)",
            "DROP TABLE #mine, ##shared",
            "TRUNCATE TABLE ##shared",
        ] {
            assert!(blocked(sql).reason.contains("global temp table"), "{sql}");
        }
        allowed("SELECT * FROM ##shared");
    }

    #[test]
    fn only_local_system_procedures() {
        allowed("EXEC sp_who");
        allowed("EXEC sys.sp_who");
        allowed("EXEC master.sys.sp_who");
        allowed("EXEC master.dbo.sp_who");
        allowed("EXEC master..sp_who");
        allowed("EXEC [master].[sys].[sp_who]");
        for sql in [
            "EXEC Lnk.master.sys.sp_who",
            "EXEC sales.sp_who",
            "EXEC dbo.sp_who",
            "EXEC otherdb.sys.sp_who",
            "EXEC otherdb..sp_who",
            "Lnk.master.sys.sp_who",
        ] {
            let b = blocked(sql);
            assert!(
                b.reason.contains("only a bare, sys. or master. name"),
                "{sql}: {}",
                b.reason
            );
            assert_eq!(
                b.advice, "Call it as sys.sp_who, or rerun with --allow-write to run it as written",
                "{sql}"
            );
        }
    }

    // R04: each refusal says how to get past it; --allow-write only where it helps.
    #[test]
    fn refusals_carry_their_own_advice() {
        assert_eq!(
            blocked("INSERT ##shared VALUES (1)").advice,
            "Use a #temp table, or rerun with --allow-write"
        );
        assert!(
            blocked("EXEC sp_spaceused N'dbo.T', N'true'")
                .advice
                .starts_with("Leave @updateusage out")
        );
        assert!(
            blocked("SELEC 1")
                .advice
                .starts_with("Fix it if it's a typo")
        );
        assert_eq!(blocked("DELETE FROM dbo.T").advice, WRITE_ADVICE);
        assert_eq!(blocked("SELECT NEXT VALUE FOR dbo.S").advice, WRITE_ADVICE);
    }

    // plan-history.md 2.16 (agent trial 2): under a profile whose write_policy is deny,
    // --allow-write is a usage error, so no refusal may offer it. The alternative short of writing
    // stays, and the advice says the profile doesn't allow writes. Without a deny profile it is as
    // before.
    #[test]
    fn refusals_under_a_deny_profile_never_offer_allow_write() {
        let denied = "profile p doesn't allow writes (write_policy = \"deny\")";
        for (sql, expected) in [
            (
                "DELETE FROM dbo.T",
                "Profile p doesn't allow writes (write_policy = \"deny\")".to_owned(),
            ),
            (
                "SELECT NEXT VALUE FOR dbo.S",
                "Profile p doesn't allow writes (write_policy = \"deny\")".to_owned(),
            ),
            (
                "INSERT ##shared VALUES (1)",
                format!("Use a #temp table; {denied}"),
            ),
            (
                "EXEC sp_spaceused N'dbo.T', N'true'",
                format!("Leave @updateusage out, or pass 'false', to only read sizes; {denied}"),
            ),
            ("SELEC 1", format!("Fix it if it's a typo; {denied}")),
            (
                "EXEC dbo.sp_who",
                format!("Call it as sys.sp_who; {denied}"),
            ),
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.advice_for(Some(&WritesOff::Profile("p".into()))),
                expected,
                "{sql}"
            );
            assert!(
                !b.advice_for(Some(&WritesOff::Profile("p".into())))
                    .contains("--allow-write"),
                "{sql}"
            );
            assert_eq!(b.advice_for(None), b.advice, "{sql}");
        }
        // Too complex to classify: simplify, nothing about writes.
        let b = too_complex(1, "test");
        assert_eq!(
            b.advice_for(Some(&WritesOff::Profile("p".into()))),
            format!("Simplify it or split it into smaller batches with GO; {denied}")
        );
        // A refusal --allow-write doesn't lift keeps its own advice.
        let check_mode = Policy {
            writes: false,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        let b = check("SET NOEXEC OFF", check_mode).expect_err("refused");
        assert_eq!(
            b.advice_for(Some(&WritesOff::Profile("p".into()))),
            b.advice
        );
        // sqlh mcp is read-only: the same shape, its own reason (owner decision 16).
        let mcp = Some(&WritesOff::Mcp);
        assert_eq!(
            blocked("DELETE FROM dbo.T").advice_for(mcp),
            "sqlh mcp is read-only"
        );
        assert_eq!(
            blocked("INSERT ##shared VALUES (1)").advice_for(mcp),
            "Use a #temp table; sqlh mcp is read-only"
        );
        // The check tool's refusal names no flag.
        assert_eq!(
            b.advice_for(mcp),
            "Remove SET NOEXEC (the check tool sets it already); write a column named NOEXEC as \
             [NOEXEC]"
        );
    }

    /// The refusal of `sql` as an agent reads it: the reason, then the advice in a run where
    /// `--allow-write` works, under a deny profile, and in `sqlh mcp`.
    fn worded(sql: &str) -> (String, String, String, String) {
        let b = blocked(sql);
        (
            b.reason.clone(),
            b.advice_for(None),
            b.advice_for(Some(&WritesOff::Profile("p".into()))),
            b.advice_for(Some(&WritesOff::Mcp)),
        )
    }

    // Decision 23, command-categories.md §6.9: what sqlh doesn't know isn't called a write.
    #[test]
    fn unknown_procedures_are_not_called_writes() {
        const DENIED: &str = "Profile p doesn't allow writes (write_policy = \"deny\")";
        const AS_WRITTEN: &str = "Rerun with --allow-write to run it as written";
        const UNKNOWN: &str =
            "isn't on sqlh's list of read-only procedures, so sqlh can't tell what it does";
        for (sql, shown) in [
            ("EXEC sp_WhoIsActive", "EXEC sp_WhoIsActive"),
            ("execute dbo.sp_BlitzCache", "EXEC dbo.sp_BlitzCache"),
            (
                "EXEC master.dbo.sp_WhoIsActive",
                "EXEC master.dbo.sp_WhoIsActive",
            ),
            ("EXEC [dbo].[usp_x] 1", "EXEC [dbo].[usp_x]"),
            ("EXEC @rc = dbo.usp_x", "EXEC dbo.usp_x"),
            ("INSERT #t EXEC dbo.usp_x", "EXEC dbo.usp_x"),
            ("EXEC sp_executesql N'SELECT 1'", "EXEC sp_executesql"),
            ("EXEC xp_cmdshell 'dir'", "EXEC xp_cmdshell"),
            ("EXEC", "EXEC ?"),
        ] {
            assert_eq!(
                worded(sql),
                (
                    format!("{shown} {UNKNOWN}"),
                    AS_WRITTEN.to_owned(),
                    DENIED.to_owned(),
                    "sqlh mcp is read-only".to_owned(),
                ),
                "{sql}"
            );
        }
        const IMPLICIT: &str = "starts the batch, so SQL Server would run it as a stored \
                                procedure (a typo?); it isn't on sqlh's list of read-only \
                                procedures";
        for (sql, shown) in [
            ("sp_WhoIsActive", "sp_WhoIsActive"),
            ("sp_WhoIsActive @find_block_leaders = 1", "sp_WhoIsActive"),
            ("dbo.Purge 5", "dbo.Purge"),
            ("[dbo].[Purge]", "[dbo].[Purge]"),
            ("SELEC 1", "SELEC"),
        ] {
            assert_eq!(
                worded(sql),
                (
                    format!("{shown} {IMPLICIT}"),
                    "Fix it if it's a typo, or rerun with --allow-write to run it as written".to_owned(),
                    "Fix it if it's a typo; profile p doesn't allow writes (write_policy = \"deny\")"
                        .to_owned(),
                    "Fix it if it's a typo; sqlh mcp is read-only".to_owned(),
                ),
                "{sql}"
            );
        }
        // What sqlh does say about a call stays what it was.
        for (sql, reason) in [
            ("EXEC ('DELETE FROM t')", "EXEC (dynamic SQL) would write"),
            (
                "EXEC @p",
                "EXEC of a procedure named by a variable would write",
            ),
        ] {
            assert_eq!(blocked(sql).reason, reason, "{sql}");
        }
    }

    // §3.2, F3: a flush isn't needed to read recent data, so the refusal says what to read.
    #[test]
    fn the_query_store_flush_gets_a_read_in_place_of_a_flag() {
        const READ: &str = "Read sys.query_store_runtime_stats instead: it has the rows not yet \
                            flushed too; aggregate by plan_id, execution_type and \
                            runtime_stats_interval_id";
        for (sql, shown) in [
            (
                "EXEC sp_query_store_flush_db",
                "EXEC sp_query_store_flush_db",
            ),
            (
                "exec SYS.SP_QUERY_STORE_FLUSH_DB",
                "EXEC SYS.SP_QUERY_STORE_FLUSH_DB",
            ),
            (
                "EXEC master.sys.sp_query_store_flush_db",
                "EXEC master.sys.sp_query_store_flush_db",
            ),
            ("sp_query_store_flush_db", "sp_query_store_flush_db"),
            (
                "[sys].[sp_query_store_flush_db]",
                "[sys].[sp_query_store_flush_db]",
            ),
        ] {
            assert_eq!(
                worded(sql),
                (
                    format!(
                        "{shown} isn't on sqlh's list of read-only procedures: it writes Query \
                         Store's in-memory data to disk"
                    ),
                    READ.to_owned(),
                    format!("{READ}; profile p doesn't allow writes (write_policy = \"deny\")"),
                    format!("{READ}; sqlh mcp is read-only"),
                ),
                "{sql}"
            );
        }
        // Its neighbours, which change what is stored, are plain unknown procedures.
        assert_eq!(
            blocked("EXEC sys.sp_query_store_force_plan 1, 2").advice,
            "Rerun with --allow-write to run it as written"
        );
        // --allow-write skips the classifier, for this as for the rest.
        let writes = Policy {
            writes: true,
            compile_only: false,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        assert_eq!(check("EXEC sys.sp_query_store_flush_db", writes), Ok(()));
    }

    // §6.9's replacements, in each form the advice takes.
    #[test]
    fn unknown_dbcc_commands_name_their_replacement_first() {
        const UNKNOWN: &str = "isn't on sqlh's list of read-only DBCC commands";
        for (sql, command, read) in [
            (
                "DBCC DBINFO WITH TABLERESULTS",
                "DBINFO",
                "DATABASEPROPERTYEX(name, 'LastGoodCheckDbTime')",
            ),
            (
                "DBCC IND (N'Sales', N'dbo.Orders', -1)",
                "IND",
                "sys.dm_db_database_page_allocations (undocumented)",
            ),
            ("DBCC LOGINFO", "LOGINFO", "sys.dm_db_log_info"),
            (
                "dbcc page (N'Sales', 1, 100, 3)",
                "PAGE",
                "sys.dm_db_page_info (SQL Server 2019 and later)",
            ),
            ("DBCC PROCCACHE", "PROCCACHE", "sys.dm_exec_cached_plans"),
            (
                "DBCC ShowContig",
                "SHOWCONTIG",
                "sys.dm_db_index_physical_stats",
            ),
            (
                "DBCC SHOWFILESTATS",
                "SHOWFILESTATS",
                "sys.dm_db_file_space_usage",
            ),
        ] {
            assert_eq!(
                worded(sql),
                (
                    format!("DBCC {command} {UNKNOWN}"),
                    format!("Read {read} instead, or rerun with --allow-write"),
                    format!(
                        "Read {read} instead; profile p doesn't allow writes (write_policy = \
                         \"deny\")"
                    ),
                    format!("Read {read} instead; sqlh mcp is read-only"),
                ),
                "{sql}"
            );
        }
        for (sql, command) in [
            ("DBCC FREEPROCCACHE", "FREEPROCCACHE"),
            ("DBCC WRITEPAGE (N'Sales', 1, 100, 0, 1, 0x00)", "WRITEPAGE"),
            ("DBCC CHECKDB WITH ESTIMATEONLY", "CHECKDB"),
        ] {
            assert_eq!(
                worded(sql),
                (
                    format!("DBCC {command} {UNKNOWN}"),
                    "Rerun with --allow-write to run it as written".to_owned(),
                    "Profile p doesn't allow writes (write_policy = \"deny\")".to_owned(),
                    "sqlh mcp is read-only".to_owned(),
                ),
                "{sql}"
            );
        }
        for (command, _) in DBCC_INSTEAD {
            assert_eq!(*command, command.to_ascii_uppercase());
            assert!(
                !in_list(DBCC_READ, command),
                "{command} is on the read list"
            );
        }
    }

    // The probes command-categories.md §6.9 names (Appendix A), and how far a name is read.
    #[test]
    fn ddl_refusals_name_the_statement() {
        for (probe, sql, statement) in [
            (
                "C6",
                "ALTER RESOURCE GOVERNOR RESET STATISTICS",
                "ALTER RESOURCE GOVERNOR",
            ),
            (
                "Q15",
                "ALTER DATABASE CURRENT SET QUERY_STORE CLEAR",
                "ALTER DATABASE",
            ),
            (
                "Q16",
                "ALTER DATABASE CURRENT SET QUERY_STORE = ON",
                "ALTER DATABASE",
            ),
            (
                "Q22",
                "ALTER DATABASE SCOPED CONFIGURATION CLEAR PROCEDURE_CACHE 0x0600",
                "ALTER DATABASE SCOPED CONFIGURATION",
            ),
            (
                "Q27",
                "ALTER DATABASE SCOPED CONFIGURATION SET MAXDOP = 4",
                "ALTER DATABASE SCOPED CONFIGURATION",
            ),
            // E8 and E9 name a temp table, which decision 26(a) allows; on a table they name it.
            (
                "",
                "CREATE STATISTICS s ON dbo.Orders (c)",
                "CREATE STATISTICS dbo.Orders",
            ),
            (
                "E25",
                "ALTER INDEX IX_Orders_CustomerId ON dbo.Orders REBUILD WITH (ONLINE = ON \
                 (WAIT_AT_LOW_PRIORITY (MAX_DURATION = 1 MINUTES, ABORT_AFTER_WAIT = BLOCKERS)))",
                "ALTER INDEX dbo.Orders",
            ),
            (
                "F10",
                "ALTER AVAILABILITY GROUP ag FAILOVER",
                "ALTER AVAILABILITY GROUP",
            ),
            (
                "F22",
                "CREATE EVENT SESSION s ON SERVER ADD EVENT sqlserver.sql_batch_completed",
                "CREATE EVENT SESSION",
            ),
            (
                "F23",
                "ALTER EVENT SESSION [system_health] ON SERVER STATE = STOP",
                "ALTER EVENT SESSION",
            ),
            (
                "I9",
                "ALTER EVENT SESSION system_health ON SERVER DROP EVENT \
                 sqlserver.xml_deadlock_report",
                "ALTER EVENT SESSION",
            ),
            (
                "J12",
                "ALTER INDEX IX_Orders_CustomerId ON dbo.Orders REORGANIZE",
                "ALTER INDEX dbo.Orders",
            ),
            (
                "J34",
                "ALTER DATABASE Sales SET SINGLE_USER WITH ROLLBACK IMMEDIATE",
                "ALTER DATABASE",
            ),
            // `DROP` as `ALTER` and `CREATE` are (decision 67); J33 had the bare `DROP`.
            ("J33", "DROP DATABASE Sales", "DROP DATABASE"),
            ("", "drop index ix on dbo.T", "DROP INDEX"),
            ("", "DROP VIEW dbo.v", "DROP VIEW"),
            ("", "DROP EVENT SESSION s ON SERVER", "DROP EVENT SESSION"),
            (
                "",
                "DROP /* a */ DATABASE\nSCOPED CREDENTIAL c",
                "DROP DATABASE SCOPED CREDENTIAL",
            ),
            // Not a statement the list names: the bare verb.
            ("", "DROP SIGNATURE FROM dbo.p BY CERTIFICATE c", "DROP"),
            ("", "DROP", "DROP"),
        ] {
            assert_eq!(
                worded(sql),
                (
                    format!("{statement} would write"),
                    WRITE_ADVICE.to_owned(),
                    "Profile p doesn't allow writes (write_policy = \"deny\")".to_owned(),
                    "sqlh mcp is read-only".to_owned(),
                ),
                "{probe}: {sql}"
            );
        }
        for (sql, reason) in [
            // In any case and however it is spaced, in sqlh's own spelling.
            (
                "alter event session s on server",
                "ALTER EVENT SESSION would write",
            ),
            (
                "ALTER /* a */ DATABASE -- b\n SCOPED\nCONFIGURATION SET MAXDOP = 4",
                "ALTER DATABASE SCOPED CONFIGURATION would write",
            ),
            // The longest statement that fits, and a database that only sounds like one.
            (
                "ALTER DATABASE SCOPED CREDENTIAL c WITH IDENTITY = 'x'",
                "ALTER DATABASE SCOPED CREDENTIAL would write",
            ),
            (
                "ALTER DATABASE SCOPED SET READ_ONLY",
                "ALTER DATABASE would write",
            ),
            (
                "ALTER DATABASE audit SET READ_ONLY",
                "ALTER DATABASE would write",
            ),
            (
                "ALTER SERVER AUDIT SPECIFICATION s WITH (STATE = ON)",
                "ALTER SERVER AUDIT SPECIFICATION would write",
            ),
            (
                "ALTER SERVER AUDIT s WITH (STATE = ON)",
                "ALTER SERVER AUDIT would write",
            ),
            (
                "ALTER SERVICE MASTER KEY REGENERATE",
                "ALTER SERVICE MASTER KEY would write",
            ),
            ("ALTER SERVICE s", "ALTER SERVICE would write"),
            ("ALTER LOGIN x DISABLE", "ALTER LOGIN would write"),
            ("ALTER PROC p AS SELECT 1", "ALTER PROC would write"),
            ("ALTER VIEW v AS SELECT 1", "ALTER VIEW would write"),
            (
                "CREATE PROCEDURE p AS SELECT 1",
                "CREATE PROCEDURE would write",
            ),
            (
                "CREATE LOGIN x WITH PASSWORD = 'y'",
                "CREATE LOGIN would write",
            ),
            (
                "CREATE XML SCHEMA COLLECTION c AS ''",
                "CREATE XML SCHEMA COLLECTION would write",
            ),
            (
                "CREATE OR ALTER VIEW v AS SELECT 1",
                "CREATE OR ALTER VIEW would write",
            ),
            ("CREATE OR ALTER", "CREATE OR ALTER would write"),
            // Past what CREATE INDEX may start with.
            (
                "CREATE CLUSTERED COLUMNSTORE INDEX ix ON #t",
                "CREATE COLUMNSTORE INDEX would write",
            ),
            (
                "CREATE PRIMARY XML INDEX ix ON #t (c)",
                "CREATE PRIMARY XML INDEX would write",
            ),
            (
                "CREATE UNIQUE STATISTICS s ON t (c)",
                "CREATE STATISTICS t would write",
            ),
            ("CREATE INDEX a.b ON #t (c)", "CREATE INDEX would write"),
            ("CREATE UNIQUE CLUSTERED", "CREATE would write"),
            // What the input says past the keyword isn't taken for a statement: only sqlh's
            // own names are shown, so a truncated or unknown one stays bare, and is refused.
            ("ALTER", "ALTER would write"),
            ("CREATE", "CREATE would write"),
            ("ALTER EVENT", "ALTER would write"),
            ("ALTER EVENT dbo.s", "ALTER would write"),
            ("ALTER [EVENT] SESSION s", "ALTER would write"),
            ("ALTER 'EVENT SESSION'", "ALTER would write"),
            ("ALTER EVENT 'x' SESSION", "ALTER would write"),
            ("ALTER NOSUCH x", "ALTER would write"),
            ("CREATE NOSUCH x", "CREATE would write"),
            // Named as before.
            (
                "ALTER TABLE dbo.T ADD x int",
                "ALTER TABLE dbo.T would write",
            ),
            ("ALTER TABLE", "ALTER TABLE ? would write"),
            (
                "CREATE TABLE dbo.T (x int)",
                "CREATE TABLE dbo.T would write",
            ),
            (
                "CREATE INDEX ix ON dbo.T (a)",
                "CREATE INDEX dbo.T would write",
            ),
            (
                "UPDATE STATISTICS dbo.T",
                "UPDATE STATISTICS dbo.T would write",
            ),
        ] {
            assert_eq!(blocked(sql).reason, reason, "{sql}");
        }
        assert_eq!(
            blocked("ALTER TABLE ##g ADD x int").reason,
            "ALTER TABLE ##g would write to a global temp table, which other sessions share"
        );
        // Only the words of a refusal change: what passed before still does.
        allowed("ALTER TABLE #t ADD x int");
        allowed("ALTER TABLE @t ADD x int");
        allowed("CREATE TABLE #t (x int)");
        allowed("CREATE UNIQUE CLUSTERED INDEX ix ON #t (x)");
        allowed("ALTER\nINDEX ix ON #t REBUILD");
        assert_eq!(
            blocked("SELECT 1\nALTER\nINDEX ix ON dbo.t REBUILD").line,
            2
        );

        for (i, statement) in DDL_STATEMENTS.iter().enumerate() {
            assert_eq!(*statement, statement.to_ascii_uppercase());
            assert!(statement.split(' ').count() <= DDL_WORDS, "{statement}");
            // The first match is the one named, so no entry may hide a longer one after it.
            for later in &DDL_STATEMENTS[i + 1..] {
                assert!(
                    !later.starts_with(&format!("{statement} ")),
                    "{statement} hides {later}"
                );
            }
        }
    }

    // A name is lookahead under the budget, read once on the way to a refusal.
    #[test]
    fn naming_a_statement_reads_a_few_tokens_once() {
        let filler = "SELECT 1\n".repeat(100_000);
        for sql in [
            format!("ALTER EVENT SESSION s\n{filler}"),
            format!("CREATE OR ALTER VIEW v\n{filler}"),
            format!("ALTER NOSUCH x\n{filler}"),
            format!("DBCC PAGE\n{filler}"),
        ] {
            assert!(work_of(&sql) < 30, "{}: {}", &sql[..20], work_of(&sql));
        }
        // Inside TOP clauses that must close first, and past the budget, the answer is as before.
        let n = 10_000;
        let nested = format!(
            "{}ALTER EVENT SESSION s{}",
            "UPDATE TOP (".repeat(n),
            ") @t ".repeat(n)
        );
        assert_eq!(blocked(&nested).reason, "ALTER EVENT SESSION would write");
        assert!(work_of(&nested) < 13 * n as u64, "{}", work_of(&nested));
        let many = "ALTER NOSUCH x\n".repeat(100_000);
        assert!(work_of(&many) < 30, "{}", work_of(&many));
        let spent = check_within("ALTER EVENT SESSION s", READ_ONLY, 0, 0).expect_err("refused");
        assert!(spent.reason.contains("too complex"), "{}", spent.reason);
    }

    // Decision 30(d), command-categories.md §6.10.
    const STATS_DETAILED: &str = "sys.dm_db_index_physical_stats(NULL, ..., 'DETAILED') would \
                                  read every page of every index in every database";
    const STATS_SAMPLED: &str = "sys.dm_db_index_physical_stats(NULL, ..., 'SAMPLED') would read \
                                 at least 1% of the pages of every index in every database";
    const STATS_REWRITE: &str = "Name the database and object, or use 'LIMITED'";

    #[test]
    fn the_wildcard_stats_call_is_refused_in_every_spelling_the_server_takes() {
        let cases: &[(&str, u32, &str)] = &[
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'SAMPLED')",
                1,
                STATS_SAMPLED,
            ),
            // `DEFAULT`, and a NULL in any place; the other arguments don't matter to the rule.
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(DEFAULT, DEFAULT, DEFAULT, DEFAULT, \
                 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(null, 5, 1, 1, 'SAMPLED')",
                1,
                STATS_SAMPLED,
            ),
            // Any case, of the name, the keyword and the mode.
            (
                "select * from SYS.DM_DB_INDEX_PHYSICAL_STATS(Null, null, NULL, nULL, 'detailed')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM Sys.Dm_Db_Index_Physical_Stats(default, 1, 1, 1, 'SaMpLeD')",
                1,
                STATS_SAMPLED,
            ),
            // Quoted and qualified, as the server takes them, trailing spaces in a name too.
            (
                "SELECT * FROM [sys].[dm_db_index_physical_stats](NULL, NULL, NULL, NULL, \
                 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM \"sys\".\"DM_DB_INDEX_PHYSICAL_STATS\"(NULL, NULL, NULL, NULL, \
                 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.[dm_db_index_physical_stats](NULL, NULL, NULL, NULL, 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM [sys ].[dm_db_index_physical_stats  ](NULL, NULL, NULL, NULL, \
                 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM master.sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, \
                 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM [Sales DB].[sys].[dm_db_index_physical_stats](NULL, NULL, NULL, \
                 NULL, 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            // How the mode is written: N'', n'', trailing spaces, a line continued by a backslash,
            // "" under QUOTED_IDENTIFIER OFF.
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAI\\\nLED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, N'SAM\\\r\nPLED')",
                1,
                STATS_SAMPLED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, N'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, n'sampled')",
                1,
                STATS_SAMPLED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED  ')",
                1,
                STATS_DETAILED,
            ),
            (
                "SET QUOTED_IDENTIFIER OFF; SELECT * FROM sys.dm_db_index_physical_stats(NULL, \
                 NULL, NULL, NULL, \"DETAILED\")",
                1,
                STATS_DETAILED,
            ),
            // Comments and newlines between any two tokens; the line is the name's.
            (
                "SELECT *\nFROM /* a */ sys -- b\n . /* c */ dm_db_index_physical_stats /* d */\n\
                 ( -- e\n NULL /* f */ , NULL,\n NULL, NULL\n, /* 'LIMITED' */ 'DETAILED' -- g\n)",
                2,
                STATS_DETAILED,
            ),
            // Parentheses, around a literal and inside the arguments before the fifth.
            (
                "SELECT * FROM sys.dm_db_index_physical_stats((NULL), (NULL), ((NULL)), NULL, \
                 ('DETAILED'))",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(((NULL)), NULL, NULL, NULL, \
                 (('SAMPLED')))",
                1,
                STATS_SAMPLED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, OBJECT_ID((N'dbo.T')), \
                 ISNULL((SELECT MAX(x) FROM (VALUES (1), (2)) AS v (x)), (1)), COALESCE(NULL, 1, \
                 2), 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            // Wherever a table can be: a subquery, an APPLY, a later statement, a CTE, a branch.
            (
                "SELECT (SELECT COUNT(*) FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, \
                 NULL, 'DETAILED')) AS n",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM (SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, \
                 NULL, 'SAMPLED')) AS s",
                1,
                STATS_SAMPLED,
            ),
            (
                "SELECT * FROM sys.databases AS d\nCROSS APPLY \
                 sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED') AS s",
                2,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.objects AS o\nOUTER APPLY \
                 sys.dm_db_index_physical_stats(DEFAULT, o.object_id, NULL, NULL, 'DETAILED')",
                2,
                STATS_DETAILED,
            ),
            (
                "SELECT 1;\nSELECT 2\nSELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, \
                 NULL, NULL, 'DETAILED')",
                3,
                STATS_DETAILED,
            ),
            (
                "WITH c AS (SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, \
                 'DETAILED')) SELECT * FROM c",
                1,
                STATS_DETAILED,
            ),
            (
                "IF 1 = 1 SELECT * INTO #t FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, \
                 NULL, 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            // The second of two calls, and one inside another's arguments, either way round.
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'LIMITED')\n\
                 SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
                2,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, (SELECT MAX(object_id) FROM \
                 sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, 'LIMITED')), NULL, \
                 NULL, 'DETAILED')",
                1,
                STATS_DETAILED,
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(), (SELECT MAX(object_id) \
                 FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'SAMPLED')), NULL, \
                 NULL, 'LIMITED')",
                1,
                STATS_SAMPLED,
            ),
        ];
        for (sql, line, reason) in cases {
            let b = blocked(sql);
            assert_eq!((b.line, b.reason.as_str()), (*line, *reason), "{sql}");
            assert_eq!(b.advice, STATS_REWRITE, "{sql}");
        }
    }

    // Decision 30(d), amended 2026-11-02. Each first argument was read on both servers with
    // `'LIMITED'` and an object id: error 2561 is that id with no database, a row or none is a real
    // database, and 245 is no number at all.
    #[test]
    fn every_literal_the_servers_take_as_no_database_is_refused() {
        for first in [
            // The owner's four.
            "0",
            "'0'",
            "''",
            "N''",
            // In parentheses, after a comment, split by a backslash, as the rule reads NULL.
            "(0)",
            "((0))",
            "('')",
            "(N'')",
            "((NULL))",
            "/*c*/ 0",
            "-- c\n''",
            "'\\\n'",
            "N'\\\r\n0'",
            // The same zero in another spelling.
            "00",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0.",
            "0.0",
            ".0",
            "0e0",
            "0E0",
            "0e",
            "0e5",
            "0e+5",
            "0e-5",
            "0e99999999999999999999999",
            // A sign is part of a number.
            "-0",
            "+0",
            "- 0",
            "-+-0",
            "-(0)",
            "(-0)",
            "-.0",
            // A fraction is cut.
            "0.5",
            "0.999999",
            ".9",
            "-.5",
            "-0.9",
            "+0.9",
            "1e-5",
            "5e-1",
            "10e-2",
            "0.1e0",
            ".01e1",
            "1.e-1",
            "1e-99999999999999999999999",
            // `money` rounds, at four decimals and then to a whole number.
            "$",
            "$0",
            "$.",
            "$.0",
            "$0.0",
            "$0.4",
            "$0.49",
            "$0.4999",
            "$.49994",
            "$ 0",
            "$ -0",
            "$+0",
            "$-.4",
            "-$0",
            "+$",
            "-$0.4",
            "\\",
            "\\0",
            "\\0.4",
            "\u{20AC}0",
            "\u{A3}0",
            "\u{A5}0",
            // Binary: the last two bytes, and odd digits are padded on the left.
            "0x",
            "0X",
            "0x0",
            "0x00",
            "0X00",
            "0x0000",
            "0x000000",
            "0x00000000",
            "0x010000",
            "0x10000",
            "0xFFFF0000",
            "+0x00",
            "0x\\\n",
            "0x\\\n0000",
            "0x00\\\n00",
            "0x00\\\r\n00",
            "0x01\\\n0000",
            "0x\\\r",
            "0X\\\r",
            "0x00\\\r",
            "0x010000\\\r",
            "(0x\\\r)",
            // A string: spaces, a sign, zeros, of each of which it needs none.
            "N'0'",
            "'00'",
            "N'00'",
            "' '",
            "N' '",
            "'   '",
            "' 0'",
            "'0 '",
            "N' 0'",
            "N'0 '",
            "'+'",
            "'-'",
            "N'+'",
            "'+0'",
            "'-0'",
            "N'-0'",
            "' +0 '",
            "' - '",
            "'+ 0'",
            "'+  00  '",
            // Without the `N`, by best fit, which depends on the code page.
            "'\u{3000}'",
            "'\u{2003}'",
            "'\u{FF10}'",
            "'\u{FF0B}'",
            "'\u{FF0D}'",
            "'\u{2212}'",
            "'\u{3000}\u{FF10}\u{3000}'",
            // Under SET QUOTED_IDENTIFIER OFF, which isn't tracked.
            "\"\"",
            "\"0\"",
            "\" \"",
        ] {
            let call = |mode: &str| {
                format!("SELECT * FROM sys.dm_db_index_physical_stats({first}, 5, 1, 1, {mode})")
            };
            assert_eq!(
                blocked(&call("'DETAILED'")).reason,
                STATS_DETAILED,
                "{first}"
            );
            assert_eq!(
                blocked(&call("N'sampled'")).reason,
                STATS_SAMPLED,
                "{first}"
            );
            assert_eq!(
                blocked(&call("0x530041004D0050004C0045004400")).reason,
                STATS_SAMPLED,
                "{first}"
            );
            allowed(&call("'LIMITED'"));
            allowed(&call("NULL"));
            allowed(&call("0x4C0049004D0049005400450044"));
            let other = format!("SELECT * FROM sys.other({first}, 5, 1, 1, 'DETAILED')");
            allowed(&other);
        }
    }

    #[test]
    fn a_first_argument_that_is_a_real_database_or_no_literal_passes() {
        for first in [
            // A real id, whatever it is written as.
            "1",
            "5",
            "001",
            "001.0",
            "1.0",
            "1.5",
            "1e0",
            "1E+0",
            "1e+0",
            "10e-1",
            "100e-2",
            "0.1e1",
            "0.01e2",
            ".1e1",
            "0.5e1",
            "$1",
            "$0.5",
            "$.5",
            "$0.99",
            "$.49995",
            "$0.49999",
            "0x01",
            "0x1",
            "0x0001",
            "0x\\\n01",
            "0x0001\\\n",
            "'1'",
            "' 1'",
            "'+1'",
            "N'5'",
            // No such database, or no such number: the servers' errors.
            "-1",
            "-$0.5",
            "99999",
            "0x0100",
            "0x00FF",
            "'-1'",
            "'0 0'",
            "'++0'",
            "'+-'",
            "'0+'",
            "'.'",
            "'0.'",
            "'0.0'",
            "'0e0'",
            "'$0'",
            "'0x0'",
            "'\t'",
            "'\n'",
            "'\u{0}'",
            "'0\u{0}'",
            "N'\u{0}'",
            "N'\u{3000}'",
            "N'\u{2003}'",
            "N'\u{FF10}'",
            "N'\u{A0}'",
            "'Sales'",
            // Function calls, columns and expressions: what the text doesn't show.
            "DB_ID()",
            "DB_ID(N'Sales')",
            "[0]",
            "[NULL]",
            "@d",
            "0 + 0",
            "0 - 1",
            "'' + ''",
            "'' COLLATE Latin1_General_CI_AS",
            "~0",
            "CAST(0 AS int)",
            // A sign on anything but a number is an expression too, though these act as NULL.
            "+''",
            "+'0'",
            "+N''",
            "+NULL",
            "-NULL",
            "+(NULL)",
            "-(NULL)",
            "-''",
            // Not literals: the servers' syntax errors.
            ".e0",
            ".0x00",
            "$0,0",
            "$ - 0",
            "0\\\n",
            "0.\\\n0",
            "0x00 00",
            "0x00\\ \n00",
            "0x00\\\r00",
        ] {
            allowed(&format!(
                "SELECT * FROM sys.dm_db_index_physical_stats({first}, 5, 1, 1, 'DETAILED')"
            ));
        }
    }

    // Measured with scoped calls: `record_count` is only there when the mode scanned.
    #[test]
    fn a_binary_mode_is_read_as_the_servers_read_it() {
        const D: &str = "440045005400410049004C0045004400";
        const S: &str = "530041004D0050004C0045004400";
        let spaces = "2000".repeat(12);
        let de = "44004500";
        let tailed = "5400410049004C0045004400";
        let joiners = |n: usize| format!("{de}{}{tailed}", "0D20".repeat(n));
        let call = |mode: &str| {
            format!("SELECT * FROM sys.dm_db_index_physical_stats(NULL, 5, 1, 1, {mode})")
        };
        let detailed = [
            format!("0x{D}"),
            format!("0X{D}"),
            format!("0x{}", D.to_lowercase()),
            // Any case, trailing spaces.
            "0x640065007400610069006C00650064".to_string(),
            format!("0x{D}20002000"),
            // A byte on its own at the end is a unit: `D`, a space, a NUL.
            "0x440045005400410049004C00450044".to_string(),
            format!("0x{D}20"),
            format!("0x{D}00"),
            // Up to a NUL.
            format!("0x{D}0000"),
            format!("0x{D}00007A007A00"),
            // Up to the 20th unit, so that what follows is never read.
            format!("0x{D}{spaces}"),
            format!("0x{D}{spaces}7A007A00"),
            format!("0x{D}{spaces}41"),
            format!("0x{D}{spaces}{}", "7A00".repeat(4_500)),
            format!("0x{}", joiners(12)),
            // Past what a collation or the function reads as nothing.
            format!("0x{de}0D20{tailed}"),
            format!("0x{de}1802{tailed}"),
            "0x44004500540041006A024C0045004400".to_string(),
            format!("0x{de}00D8{tailed}"),
            format!("0x{de}00DC{tailed}"),
            format!("0x{de}FDFF{tailed}"),
            format!("0x{de}3DD800DE{tailed}"),
            // Odd digits have a 0 in front: U+200D, then the mode.
            format!("0xD20{D}"),
            // Split by a backslash at a line's end, anywhere.
            format!("0x\\\n{D}"),
            format!("0x{D}\\\n"),
            format!("0x4400\\\n4500\\\n{tailed}"),
            format!("0x44004\\\n500{tailed}"),
            format!("0x44004500\\\r\n{tailed}"),
            format!("0x4400\\\n\\\n4500{tailed}"),
            // Ended by a backslash and a lone CR.
            format!("0x{D}\\\r"),
            // As the rule reads the string.
            format!("(0x{D})"),
            format!("((0x{D}))"),
            format!("/*c*/ 0x{D}"),
            // A full-width letter, which `mode_letters` takes, is the servers' error 2561 here.
            "0x24FF45005400410049004C0045004400".to_string(),
        ];
        for mode in &detailed {
            assert_eq!(blocked(&call(mode)).reason, STATS_DETAILED, "{mode}");
        }
        for mode in [format!("0x{S}"), format!("0x{S}0000"), format!("0x{S}20")] {
            assert_eq!(blocked(&call(&mode)).reason, STATS_SAMPLED, "{mode}");
        }
        for mode in [
            // The mode that doesn't scan, as binary: the rewrite the refusal offers.
            "0x4C0049004D0049005400450044".to_string(),
            "0x6C0069006D0069007400650064".to_string(),
            // Empty: the function's default.
            "0x".to_string(),
            "0x00".to_string(),
            format!("0x0000{D}"),
            // Single bytes, big-endian, and what else reads as no mode: error 2561.
            "0x44455441494C4544".to_string(),
            "0x53414D504C4544".to_string(),
            "0x00440045005400410049004C00450044".to_string(),
            "0x440012015400410049004C0045004400".to_string(),
            format!("0x{D}41"),
            format!("0x{S}7A"),
            format!("0x2000{D}"),
            format!("0x0{D}"),
            "0x4400450054000000410049004C0045004400".to_string(),
            format!("0x{}", joiners(13)),
            // Not a binary literal: the servers' error 102.
            format!("0x44004500\\\r{tailed}"),
            format!("0x44004500\\\n  {tailed}"),
            format!("0x44004500\\ \n{tailed}"),
            // Expressions: what the text doesn't show.
            format!("+0x{D}"),
            format!("0x{D} + 0x00"),
            "+'DETAILED'".to_string(),
            "5".to_string(),
            "$0".to_string(),
        ] {
            allowed(&call(&mode));
        }
    }

    // On both servers `SELECT 0xAA\<LF>AWAITFOR DELAY ...` waited, past a word `AWAITFOR` the guard
    // used to read after the literal.
    #[test]
    fn a_keyword_after_a_binary_literal_split_over_lines_is_seen() {
        let b = blocked("SELECT 0xAA\\\nAUPDATE dbo.T SET a = 1");
        assert_eq!((b.line, b.reason.as_str()), (2, "UPDATE dbo.T would write"));
        let b = blocked("SELECT 0x\\\nAA\\\r\nBB\nDELETE dbo.T");
        assert_eq!((b.line, b.reason.as_str()), (4, "DELETE dbo.T would write"));
        allowed("SELECT 0xAA\\\nBB AS a, 0x\\\n AS b");
    }

    // Decoded lazily, and a literal is read by one scan: `read_stats_call` says why.
    #[test]
    fn a_long_binary_literal_costs_no_more_than_its_length() {
        let bytes = 1_000_000;
        // Its charge is one read a 32 bytes, for the pass and for the scan.
        let most = 2 * (bytes / 32) as u64 + 100;
        for sql in [
            format!(
                "SELECT * FROM sys.dm_db_index_physical_stats(0x{}, 5, 1, 1, 'DETAILED')",
                "01".repeat(bytes / 2)
            ),
            format!(
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 5, 1, 1, 0x{})",
                "7A00".repeat(bytes / 4)
            ),
            format!(
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 5, 1, 1, 0x{})",
                "4C0049004D0049005400450044".repeat(bytes / 26)
            ),
        ] {
            allowed(&sql);
            assert!(work_of(&sql) < most, "{}", work_of(&sql));
        }
        let sql = format!(
            "SELECT * FROM sys.dm_db_index_physical_stats(0x{}, 5, 1, 1, 'SAMPLED')",
            "00".repeat(bytes / 2)
        );
        assert_eq!(blocked(&sql).reason, STATS_SAMPLED);
        let sql = format!(
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 5, 1, 1, 0x440045005400410049004C0045004400{})",
            "20".repeat(bytes / 2)
        );
        assert_eq!(blocked(&sql).reason, STATS_DETAILED);
        // The work above doesn't charge for decoding, which stops at the mode's 20 units.
        assert_eq!(binary_as_text(&"4100".repeat(1_000)), "A".repeat(20));
    }

    #[test]
    fn the_wildcard_stats_refusal_offers_no_flag_anywhere() {
        let b = blocked("SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILED')");
        for off in [
            None,
            Some(WritesOff::Mcp),
            Some(WritesOff::Profile("d".into())),
        ] {
            assert_eq!(b.advice_for(off.as_ref()), STATS_REWRITE, "{off:?}");
        }
    }

    // Decision 30(e), command-categories.md §6.3.
    const MCP: Policy = Policy {
        writes: false,
        compile_only: false,
        reused_session: true,
        lock_timeout: 10,
        snapshot: false,
    };
    const MCP_CHECK: Policy = Policy {
        writes: false,
        compile_only: true,
        reused_session: true,
        lock_timeout: 10,
        snapshot: false,
    };
    const STATE_ADVICE: &str = "Run it with the sqlh CLI, whose session ends with the run";

    fn state_reason(what: &str) -> String {
        format!("{what} leaves session state sqlh mcp's reset isn't known to clear")
    }

    /// The refusal of `sql` in a CLI read-only run and in `sqlh mcp`, which slice 3's reads
    /// share but for `EXECUTE AS`.
    fn blocked_in_both(sql: &str) -> Blocked {
        let mcp = check(sql, MCP).expect_err(&format!("should be blocked in sqlh mcp: {sql}"));
        let cli = blocked(sql);
        assert_eq!((&mcp.reason, mcp.line), (&cli.reason, cli.line), "{sql}");
        cli
    }

    fn allowed_in_both(sql: &str) {
        allowed(sql);
        assert_eq!(
            check(sql, MCP),
            Ok(()),
            "should be allowed in sqlh mcp: {sql}"
        );
    }

    // Decision 26(a), command-categories.md §6.1: procedures that only read, with no argument
    // that decides it, in every spelling `check_proc` takes; live check 4 ran each in the wrapper.
    #[test]
    fn round_two_procedures_are_reads() {
        for proc in [
            "sp_helplogins",
            "sp_helpsrvrole",
            "sp_helpsrvrolemember",
            "sp_helpntgroup",
            "sp_srvrolepermission",
            "sp_dbfixedrolepermission",
            "sp_linkedservers",
            "sp_helplinkedsrvlogin",
            "sp_helpserver",
        ] {
            allowed_in_both(&format!("EXEC {proc}"));
            allowed_in_both(&format!("EXEC sys.{proc}"));
            allowed_in_both(proc);
        }
        allowed_in_both("EXEC sp_helplogins N'sa'");
        allowed_in_both("EXEC sp_helpsrvrolemember N'sysadmin'");
        allowed_in_both("EXEC sp_helplinkedsrvlogin N'lnk'");
    }

    // Decision 26(a1): the one-shot form, in sqlh mcp too; a repeat interval never ends.
    #[test]
    fn sp_server_diagnostics_runs_only_once() {
        for sql in [
            "EXEC sp_server_diagnostics",
            "EXEC sp_server_diagnostics 0",
            "EXEC sp_server_diagnostics @repeat_interval = 0",
            "EXEC sp_server_diagnostics @REPEAT_INTERVAL=0;",
            "EXEC sys.sp_server_diagnostics 0\nSELECT 1",
            "sp_server_diagnostics",
            "sp_server_diagnostics 0",
            "EXEC @rc = sp_server_diagnostics 0",
            "CREATE TABLE #d (t datetime, c sysname, s int, d nvarchar(60), x xml);\n\
             INSERT INTO #d EXEC sp_server_diagnostics;",
        ] {
            allowed_in_both(sql);
        }
        const REASON: &str = "sp_server_diagnostics reports once only with a repeat interval \
                              of 0: from 5 s up it reports again and again and never ends";
        const INSTEAD: &str = "Leave @repeat_interval out, or pass 0, for one report";
        for sql in [
            "EXEC sp_server_diagnostics 5",
            "EXEC sp_server_diagnostics @repeat_interval = 5",
            "EXEC sp_server_diagnostics @repeat_interval = @n",
            "EXEC sp_server_diagnostics @n",
            "EXEC sp_server_diagnostics 00",
            "EXEC sp_server_diagnostics -0",
            "EXEC sp_server_diagnostics (0)",
            "EXEC sp_server_diagnostics 0.0",
            "EXEC sp_server_diagnostics '0'",
            "EXEC sp_server_diagnostics DEFAULT",
            "EXEC sp_server_diagnostics NULL",
            "EXEC sp_server_diagnostics 0 OUTPUT",
            "EXEC sp_server_diagnostics 0, 0",
            "EXEC sp_server_diagnostics @other = 0",
            "EXEC sp_server_diagnostics @repeat_interval =",
            // A parameter name the server may fold to `@repeat_interval` is read as it.
            "EXEC sp_server_diagnostics @repeat_\u{200C}interval = 5",
            "sp_server_diagnostics 5",
            "EXEC sp_server_diagnostics;1 5",
        ] {
            let b = blocked_in_both(sql);
            assert_eq!(
                (b.reason.as_str(), b.advice.as_str(), b.lifted_by_write),
                (REASON, INSTEAD, false),
                "{sql}"
            );
            assert_eq!(b.advice_for(Some(&WritesOff::Mcp)), INSTEAD, "{sql}");
        }
        // A folded name with 0 is the one-shot call whichever parameter it names.
        allowed("EXEC sp_server_diagnostics @r\u{E9}peat_interval = 0");
    }

    // Decision 26(a): the arguments that make these write.
    #[test]
    fn round_two_argument_checks_allow_only_the_reads() {
        for sql in [
            "EXEC sp_autostats N'dbo.t'",
            "EXEC sp_autostats @tblname = N'dbo.t'",
            "EXEC sp_autostats @tblname = N'dbo.t', @indname = N'ix'",
            "EXEC sp_autostats N'dbo.t', @indname = N'ix'",
            "EXEC sp_spaceused N'dbo.t', 'false'",
            "EXEC sp_spaceused N'dbo.t', N'FALSE'",
            "EXEC sp_spaceused @objname = N'dbo.t', @updateusage = 'False'",
            "EXEC sp_spaceused @updateusage = N'false'",
            "EXEC sp_spaceused N'dbo.t', 'false', 'ALL'",
            "EXEC sp_spaceused N'dbo.t', 'false', @oneresultset = 1",
            "EXEC sp_change_users_login 'Report'",
            "EXEC sp_change_users_login N'REPORT'",
            "EXEC sp_change_users_login @Action = 'report'",
            "EXEC sys.sp_change_users_login 'Report'; SELECT 1",
        ] {
            allowed_in_both(sql);
        }
        const AUTOSTATS: &str = "sp_autostats with @flagc (named, or as the second argument) \
                                 turns automatic statistics updates on or off";
        const SPACEUSED: &str = "sp_spaceused with @updateusage other than 'false' (named, or as \
                                 the second argument) runs DBCC UPDATEUSAGE, which writes";
        const USERS: &str = "sp_change_users_login with anything but 'Report' alone changes \
                             which login a user maps to";
        for (sql, reason) in [
            ("EXEC sp_autostats N'dbo.t', 'OFF'", AUTOSTATS),
            ("EXEC sp_autostats N'dbo.t', @flagc = 'ON'", AUTOSTATS),
            ("EXEC sp_autostats N'dbo.t', NULL, N'ix'", AUTOSTATS),
            ("EXEC sp_spaceused N'dbo.t', 'true'", SPACEUSED),
            ("EXEC sp_spaceused N'dbo.t', NULL", SPACEUSED),
            ("EXEC sp_spaceused N'dbo.t', @u", SPACEUSED),
            ("EXEC sp_spaceused N'dbo.t', 'false ' ", SPACEUSED),
            ("EXEC sp_spaceused N'dbo.t', 'fal' + 'se'", SPACEUSED),
            ("EXEC sp_spaceused N'dbo.t', \"false\"", SPACEUSED),
            ("EXEC sp_spaceused @updateusage = 'true'", SPACEUSED),
            ("EXEC sp_change_users_login", USERS),
            ("EXEC sp_change_users_login 'Auto_Fix', N'u'", USERS),
            ("EXEC sp_change_users_login 'Update_One', N'u', N'l'", USERS),
            ("EXEC sp_change_users_login 'Report', N'u'", USERS),
            (
                "EXEC sp_change_users_login @Action = 'Report', @UserNamePattern = N'u'",
                USERS,
            ),
            ("EXEC sp_change_users_login @UserNamePattern = N'u'", USERS),
            ("EXEC sp_change_users_login @a", USERS),
            ("EXEC sp_change_users_login Report", USERS),
        ] {
            let b = blocked_in_both(sql);
            assert_eq!(b.reason, reason, "{sql}");
            assert!(b.lifted_by_write, "{sql}");
        }
    }

    // The msdb rule (decision 26(a)): exactly `msdb.dbo.`, in lower case.
    #[test]
    fn agent_and_mail_procedures_are_read_only_as_msdb_dbo() {
        for proc in MSDB_PROCS {
            let lower = proc.to_ascii_lowercase();
            allowed_in_both(&format!("EXEC msdb.dbo.{lower}"));
            allowed_in_both(&format!("EXEC [msdb].[dbo].[{lower}]"));
            allowed_in_both(&format!("msdb.dbo.{lower}"));
            for (sql, reason) in [
                (
                    format!("EXEC {lower}"),
                    format!(
                        "EXEC {lower}: only msdb.dbo.{lower} is taken as the msdb procedure (it \
                         exists only in msdb, and another database or schema can name a \
                         different one)"
                    ),
                ),
                (
                    format!("EXEC dbo.{lower}"),
                    format!(
                        "EXEC dbo.{lower}: only msdb.dbo.{lower} is taken as the msdb procedure \
                         (it exists only in msdb, and another database or schema can name a \
                         different one)"
                    ),
                ),
                (
                    format!("EXEC msdb..{lower}"),
                    format!(
                        "EXEC msdb..{lower}: only msdb.dbo.{lower} is taken as the msdb \
                         procedure (it exists only in msdb, and another database or schema can \
                         name a different one)"
                    ),
                ),
                (
                    format!("EXEC msdb.sys.{lower}"),
                    format!(
                        "EXEC msdb.sys.{lower}: only msdb.dbo.{lower} is taken as the msdb \
                         procedure (it exists only in msdb, and another database or schema can \
                         name a different one)"
                    ),
                ),
                (
                    format!("EXEC lnk.msdb.dbo.{lower}"),
                    format!(
                        "EXEC lnk.msdb.dbo.{lower}: only msdb.dbo.{lower} is taken as the msdb \
                         procedure (it exists only in msdb, and another database or schema can \
                         name a different one)"
                    ),
                ),
                (
                    format!("EXEC MSDB.dbo.{lower}"),
                    format!(
                        "EXEC MSDB.dbo.{lower}: only the lowercase spelling is taken as the \
                         msdb procedure (on a case-sensitive server another case can name a \
                         different one)"
                    ),
                ),
                (
                    format!("EXEC msdb.DBO.{lower}"),
                    format!(
                        "EXEC msdb.DBO.{lower}: only the lowercase spelling is taken as the \
                         msdb procedure (on a case-sensitive server another case can name a \
                         different one)"
                    ),
                ),
                (
                    format!("EXEC msdb.dbo.{proc}"),
                    format!(
                        "EXEC msdb.dbo.{proc}: only the lowercase spelling is taken as the \
                         msdb procedure (on a case-sensitive server another case can name a \
                         different one)"
                    ),
                ),
            ] {
                let b = blocked_in_both(&sql);
                assert_eq!(b.reason, reason, "{sql}");
                assert!(b.lifted_by_write, "{sql}");
            }
        }
        // The other procedures of msdb stay unknown: a job's start or a mail's send.
        for sql in [
            "EXEC msdb.dbo.sp_start_job N'j'",
            "EXEC msdb.dbo.sp_send_dbmail @body = N'x'",
            "EXEC msdb.dbo.sp_help_jobs",
        ] {
            assert!(
                blocked_in_both(sql)
                    .reason
                    .contains("isn't on sqlh's list of read-only procedures"),
                "{sql}"
            );
        }
    }

    // Decision 26(a) and (c): DBCC commands that read in one form, and MEMORYSTATUS.
    #[test]
    fn round_two_dbcc_commands_read_in_their_literal_form() {
        for sql in [
            "DBCC MEMORYSTATUS",
            "DBCC SQLPERF(LOGSPACE)",
            "DBCC SQLPERF (logspace)",
            "DBCC SQLPERF('LOGSPACE')",
            "DBCC SQLPERF(N'LogSpace') WITH NO_INFOMSGS",
            "DBCC SQLPERF(LOGSPACE);\nSELECT 1",
            "DBCC SQLPERF(LOGSPACE) SELECT 1",
            "DBCC CHECKIDENT ('dbo.t', NORESEED)",
            "DBCC CHECKIDENT (N'#t', noreseed) WITH NO_INFOMSGS",
            "DBCC CHECKIDENT (dbo.t, NORESEED)",
            "DBCC CHECKIDENT ([dbo].[t], NORESEED);",
            "DBCC CHECKIDENT (#t, NORESEED)",
            "DBCC CHECKCONSTRAINTS (N'dbo.t')",
            "DBCC CHECKCONSTRAINTS ('ck_t') WITH ALL_CONSTRAINTS",
            "DBCC CHECKCONSTRAINTS ([dbo].[t]) WITH ALL_ERRORMSGS, NO_INFOMSGS",
            "DBCC CHECKCONSTRAINTS (t)",
        ] {
            allowed_in_both(sql);
        }
        const SQLPERF: &str = "DBCC SQLPERF is taken only as LOGSPACE: with a statistics name \
                               and CLEAR it resets server statistics";
        const CHECKIDENT: &str = "DBCC CHECKIDENT without NORESEED can reseed the table's identity";
        const CHECKCONSTRAINTS: &str = "DBCC CHECKCONSTRAINTS without a table or constraint \
                                        checks every constraint of every table in the database";
        for (sql, reason, form) in [
            (
                "DBCC SQLPERF(\"sys.dm_os_wait_stats\", CLEAR)",
                SQLPERF,
                "DBCC SQLPERF(LOGSPACE)",
            ),
            (
                "DBCC SQLPERF(LOGSPACE, CLEAR)",
                SQLPERF,
                "DBCC SQLPERF(LOGSPACE)",
            ),
            ("DBCC SQLPERF(UMSSTATS)", SQLPERF, "DBCC SQLPERF(LOGSPACE)"),
            // An empty quoted name names nothing; `""` is a string under QUOTED_IDENTIFIER OFF.
            (
                "DBCC CHECKCONSTRAINTS ([])",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (\"\")",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (dbo.[ ])",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            // R92: a backslash at a line's end joins the string's lines, leaving it blank.
            (
                "DBCC CHECKCONSTRAINTS (\" \\\r\n\")",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKIDENT (\"\\\n\", NORESEED)",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            ("DBCC SQLPERF LOGSPACE", SQLPERF, "DBCC SQLPERF(LOGSPACE)"),
            ("DBCC SQLPERF(@x)", SQLPERF, "DBCC SQLPERF(LOGSPACE)"),
            (
                "DBCC SQLPERF('LOGSPACE ')",
                SQLPERF,
                "DBCC SQLPERF(LOGSPACE)",
            ),
            (
                "DBCC SQLPERF(LOGSP\u{200C}ACE)",
                SQLPERF,
                "DBCC SQLPERF(LOGSPACE)",
            ),
            (
                "DBCC SQLPERF(LOGSPACE) WITH TABLERESULTS",
                SQLPERF,
                "DBCC SQLPERF(LOGSPACE)",
            ),
            (
                "DBCC SQLPERF(LOGSPACE) WITH NO_INFOMSGS, TABLERESULTS",
                SQLPERF,
                "DBCC SQLPERF(LOGSPACE)",
            ),
            ("DBCC SQLPERF", SQLPERF, "DBCC SQLPERF(LOGSPACE)"),
            (
                "DBCC CHECKIDENT ('dbo.t')",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKIDENT ('dbo.t', RESEED)",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKIDENT ('dbo.t', RESEED, 10)",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKIDENT ('dbo.t', NORESEED, 10)",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKIDENT (@t, NORESEED)",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKIDENT ('', NORESEED)",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKIDENT ('dbo.t', 'NORESEED')",
                CHECKIDENT,
                "DBCC CHECKIDENT (N'<table>', NORESEED)",
            ),
            (
                "DBCC CHECKCONSTRAINTS",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS WITH ALL_CONSTRAINTS",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS ('')",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (N'  ')",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (NULL)",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (@t)",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (1234)",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
            (
                "DBCC CHECKCONSTRAINTS (N'a', N'b')",
                CHECKCONSTRAINTS,
                "DBCC CHECKCONSTRAINTS (N'<table or constraint>')",
            ),
        ] {
            let b = blocked_in_both(sql);
            assert_eq!(
                (b.reason.as_str(), b.instead.as_deref()),
                (
                    reason,
                    Some(format!("Write it as {form} to only read").as_str())
                ),
                "{sql}"
            );
            assert_eq!(
                b.advice,
                format!(
                    "Write it as {form} to only read, or rerun with --allow-write to run it as written"
                ),
                "{sql}"
            );
        }
    }

    // Decision 106: the header reads of a local backup, inside the wrapper.
    #[test]
    fn restore_reads_a_local_backups_header_only() {
        for sql in [
            r"RESTORE HEADERONLY FROM DISK = N'C:\Backup\Sales.bak'",
            r"RESTORE FILELISTONLY FROM DISK = N'C:\Backup\Sales.bak'",
            r"RESTORE LABELONLY FROM DISK = N'C:\Backup\Sales.bak'",
            r"restore headeronly from disk = 'D:/b/s.bak' with file = 2",
            r"RESTORE HEADERONLY FROM DISK = N'C:\a.bak', DISK = N'C:\b.bak' WITH FILE = 1;",
            r"RESTORE FILELISTONLY FROM DISK = N'Sales.bak'; SELECT 1",
            "RESTORE FILELISTONLY FROM DISK = N'C:\\b\\s.bak'\nSELECT 1",
            r"RESTORE HEADERONLY FROM DISK = N'\Backup\s.bak'",
            r"RESTORE HEADERONLY FROM DISK = N'C:\\host\s.bak'",
            r"RESTORE HEADERONLY FROM DISK = N'C:\x''s.bak'",
        ] {
            allowed_in_both(sql);
        }
        const FORM: &str = "Leave the other options out, or rerun with --allow-write to run it \
                            as written";
        const ELSEWHERE: &str = "Copy the backup to a disk on the server and name that path, or \
                                 rerun with --allow-write to run it as written";
        // A share or a URL, named by its place, never shown: a URL can carry a signed token (R84).
        for (sql, read, disk) in [
            (
                r"RESTORE HEADERONLY FROM DISK = N'\\host\share\s.bak'",
                "HEADERONLY",
                1,
            ),
            (
                r"RESTORE FILELISTONLY FROM DISK = N'//host/share/s.bak'",
                "FILELISTONLY",
                1,
            ),
            (
                r"RESTORE LABELONLY FROM DISK = N'  /\host\s.bak'",
                "LABELONLY",
                1,
            ),
            (
                "RESTORE HEADERONLY FROM DISK = \
                 'https://acct.blob.core.windows.net/c/s.bak?sv=1&sig=SECRET_MARKER'",
                "HEADERONLY",
                1,
            ),
            // A backslash at a line's end joins the lines: this is `\\host`.
            (
                "RESTORE HEADERONLY FROM DISK = N'\\\\\r\n\\host\\s.bak'",
                "HEADERONLY",
                1,
            ),
            (
                "RESTORE HEADERONLY FROM DISK = N'\u{3000}\\\\host\\s.bak'",
                "HEADERONLY",
                1,
            ),
        ] {
            let b = blocked_in_both(sql);
            let reason = format!(
                "RESTORE {read}'s DISK {disk} names a path on another host, which the server \
                 would open"
            );
            assert_eq!(
                (b.reason.as_str(), b.advice.as_str()),
                (reason.as_str(), ELSEWHERE),
                "{sql}"
            );
            assert!(!b.reason.contains("SECRET_MARKER"));
        }
        // R93: a namespace path can be local, so its refusal doesn't call it another host's.
        for (sql, disk) in [
            (r"RESTORE HEADERONLY FROM DISK = N'\\?\C:\Backup\s.bak'", 1),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\a.bak', DISK = N'\\?\UNC\h\s.bak'",
                2,
            ),
            (r"RESTORE HEADERONLY FROM DISK = N'\??\UNC\h\s.bak'", 1),
            (r"RESTORE HEADERONLY FROM DISK = N'\\.\NUL'", 1),
            (r"RESTORE HEADERONLY FROM DISK = N' //?/C:/s.bak'", 1),
            (r"RESTORE HEADERONLY FROM DISK = N'/??/C:\s.bak'", 1),
            (r"RESTORE HEADERONLY FROM DISK = N'\\?'", 1),
        ] {
            let b = blocked_in_both(sql);
            let reason = format!(
                r"RESTORE HEADERONLY's DISK {disk} starts with a Windows namespace prefix (\\?\, \\.\ or \??\), which can lead to a share or a device as well as a file"
            );
            assert_eq!(
                (b.reason.as_str(), b.advice.as_str()),
                (
                    reason.as_str(),
                    r"Name the file by its drive path, as D:\Backup\<file>.bak, or rerun with --allow-write to run it as written"
                ),
                "{sql}"
            );
        }
        // R85: a Windows device is no backup file, whatever its extension or case.
        for (sql, device) in [
            (r"RESTORE HEADERONLY FROM DISK = N'NUL'", "NUL"),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\Backup\nul.bak'",
                "nul",
            ),
            (r"RESTORE HEADERONLY FROM DISK = N'C:Con . bak'", "Con"),
            (r"RESTORE HEADERONLY FROM DISK = N'D:/x/COM1.bak'", "COM1"),
            (r"RESTORE HEADERONLY FROM DISK = N'lpt9:'", "lpt9"),
            (r"RESTORE HEADERONLY FROM DISK = N'AUX.'", "AUX"),
            (
                "RESTORE HEADERONLY FROM DISK = N'COM\u{b9}.bak'",
                "COM\u{b9}",
            ),
            (r"RESTORE HEADERONLY FROM DISK = N'conout$'", "conout$"),
        ] {
            let b = blocked_in_both(sql);
            assert_eq!(
                (b.reason.as_str(), b.advice.as_str()),
                (
                    format!(
                        "RESTORE HEADERONLY's DISK 1 names the Windows device {device}, not a file"
                    )
                    .as_str(),
                    "Name a backup file on a disk of the server, or rerun with --allow-write to \
                     run it as written"
                ),
                "{sql}"
            );
        }
        for sql in [
            r"RESTORE HEADERONLY FROM DISK = N'C:\Backup\nulls.bak'",
            r"RESTORE HEADERONLY FROM DISK = N'C:\NUL\s.bak'",
            r"RESTORE HEADERONLY FROM DISK = N'COM10.bak'",
            r"RESTORE HEADERONLY FROM DISK = N'console.bak'",
        ] {
            allowed_in_both(sql);
        }
        // Slice 3's internal review: without the `N`, best fit turns `＼` into `\` and `：／` into
        // `:/` on both servers, so a path beyond ASCII is taken only with it.
        allowed_in_both("RESTORE HEADERONLY FROM DISK = N'D:\\Bäckup\\＼＼s.bak'");
        for (sql, disk) in [
            ("RESTORE HEADERONLY FROM DISK = '＼＼host＼share＼s.bak'", 1),
            ("RESTORE HEADERONLY FROM DISK = 'http：／／host/s.bak'", 1),
            ("RESTORE HEADERONLY FROM DISK = '¥¥host¥s.bak'", 1),
            (
                "RESTORE HEADERONLY FROM DISK = N'C:\\a.bak', DISK = 'D:\\Bäckup\\s.bak'",
                2,
            ),
        ] {
            let b = blocked_in_both(sql);
            let reason = format!(
                "RESTORE HEADERONLY's DISK {disk} is a path without N, which is converted to the \
                 database's code page first, where characters beyond ASCII can become \\ or /"
            );
            assert_eq!(
                (b.reason.as_str(), b.advice.as_str()),
                (
                    reason.as_str(),
                    "Write the path as N'<path>', or rerun with --allow-write to run it as \
                     written"
                ),
                "{sql}"
            );
        }
        for (sql, reason, advice) in [
            (
                r"RESTORE HEADERONLY FROM URL = N'https://a/c/s.bak'",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM DISK = @path",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\s.bak' WITH FILE = 1, PASSWORD = 'x'",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\s.bak' WITH FILE = @n",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\s.bak' WITH MEDIANAME = N'm'",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM TAPE = N'\\.\tape0'",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\s.bak', TAPE = N'x'",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE HEADERONLY FROM DISK = N'C:\s.bak' WITH FILE = 1 WITH x AS (SELECT 1 AS a) SELECT a FROM x",
                "RESTORE HEADERONLY is taken only as RESTORE HEADERONLY FROM DISK = N'<path>' \
                 [WITH FILE = <number>]",
                FORM,
            ),
            (
                r"RESTORE VERIFYONLY FROM DISK = N'C:\s.bak'",
                "RESTORE VERIFYONLY reads every page of the backup",
                "Read its header with RESTORE HEADERONLY instead, or rerun with --allow-write to \
                 run it as written",
            ),
            (
                r"RESTORE DATABASE Sales FROM DISK = N'C:\s.bak' WITH REPLACE",
                "RESTORE is not allowed in read-only mode (if it is a column name, write it as \
                 [RESTORE])",
                WRITE_ADVICE,
            ),
            (
                r"RESTORE LOG Sales FROM DISK = N'C:\s.trn'",
                "RESTORE is not allowed in read-only mode (if it is a column name, write it as \
                 [RESTORE])",
                WRITE_ADVICE,
            ),
        ] {
            let b = blocked_in_both(sql);
            assert_eq!(
                (b.reason.as_str(), b.advice.as_str()),
                (reason, advice),
                "{sql}"
            );
        }
        for (path, local) in [
            (r"C:\Backup\s.bak", true),
            (r"C:/Backup/s.bak", true),
            (r"\Backup\s.bak", true),
            ("s.bak", true),
            ("", true),
            (r"C:\\host\s.bak", true),
            (r"\\host\share", false),
            ("//host/share", false),
            (r"/\host", false),
            (r"\/host", false),
            (r"\\?\C:\s.bak", false),
            (r"\\.\pipe\x", false),
            (r"\??\UNC\host\s", false),
            (r"/??/C:\s", false),
            (" \t\\\\host", false),
            ("\u{3000}\\\\host", false),
            ("\u{0}\\\\host", false),
            ("https://host/s", false),
            ("C:\\a://b", false),
        ] {
            assert_eq!(is_local_path(path), local, "{path:?}");
        }
        for (path, namespace) in [
            (r"\\?\C:\s.bak", true),
            (r"\\.\pipe\x", true),
            (r"\??\UNC\host\s", true),
            (r"/??/C:\s", true),
            (r"/\?/C:\s", true),
            (" \t\\\\?\\C:", true),
            (r"\\host\share", false),
            // R97: Windows makes the namespace's root of these.
            (r"\\?", true),
            ("//.", true),
            (r"\\?x", false),
            (r"\??", false),
            (r"\?\C:\s", false),
            (r"C:\?\s", false),
            ("", false),
        ] {
            assert_eq!(in_namespace(path), namespace, "{path:?}");
        }
    }

    // Decision 26(a)'s scratch additions: statistics, indexes and MERGE on a temp table.
    #[test]
    fn temp_table_statistics_indexes_and_merge_are_scratch() {
        for sql in [
            "UPDATE STATISTICS #t",
            "UPDATE STATISTICS #t WITH FULLSCAN",
            "UPDATE STATISTICS #t (s) WITH SAMPLE 50 PERCENT",
            "CREATE STATISTICS s ON #t (c)",
            "CREATE STATISTICS s ON #t (c) WITH FULLSCAN, NORECOMPUTE",
            "ALTER INDEX ALL ON #t REBUILD",
            "ALTER INDEX ix ON #t REORGANIZE",
            "ALTER INDEX [ix] ON #t REBUILD WITH (FILLFACTOR = 80)",
            "MERGE INTO #t AS t USING (VALUES (1)) AS s (i) ON t.i = s.i \
             WHEN MATCHED THEN UPDATE SET i = 2 \
             WHEN NOT MATCHED THEN INSERT (i) VALUES (s.i) \
             WHEN NOT MATCHED BY SOURCE THEN DELETE;",
            "MERGE INTO @t USING dbo.s ON 1 = 0 WHEN NOT MATCHED THEN INSERT DEFAULT VALUES;",
            "MERGE INTO #t USING dbo.s ON 1 = 0 WHEN MATCHED THEN DELETE OUTPUT deleted.* INTO #log;",
            "WITH s AS (SELECT 1 AS i) MERGE INTO #t USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
        ] {
            allowed_in_both(sql);
        }
        for (sql, reason) in [
            (
                "UPDATE STATISTICS dbo.T",
                "UPDATE STATISTICS dbo.T would write",
            ),
            (
                "UPDATE STATISTICS T WITH ROWCOUNT = 1",
                "UPDATE STATISTICS T would write",
            ),
            (
                "UPDATE STATISTICS ##t",
                "UPDATE STATISTICS ##t would write to a global temp table, which other sessions \
                 share",
            ),
            (
                "UPDATE STATISTICS #t.dbo",
                "UPDATE STATISTICS #t.dbo would write",
            ),
            (
                "UPDATE STATISTICS tempdb..#t",
                "UPDATE STATISTICS tempdb..#t isn't read as a temp table: only the bare name is",
            ),
            (
                "CREATE STATISTICS s ON dbo.T (c)",
                "CREATE STATISTICS dbo.T would write",
            ),
            (
                "ALTER INDEX ix ON dbo.T REBUILD",
                "ALTER INDEX dbo.T would write",
            ),
            ("ALTER INDEX ALL ON T DISABLE", "ALTER INDEX T would write"),
            (
                "ALTER INDEX ix ON ##t REBUILD",
                "ALTER INDEX ##t would write to a global temp table, which other sessions share",
            ),
            (
                "MERGE INTO dbo.T USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
                "MERGE INTO dbo.T would write",
            ),
            (
                "MERGE INTO ##t USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
                "MERGE INTO ##t would write to a global temp table, which other sessions share",
            ),
            (
                "MERGE #t USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
                "MERGE #t is read as a write to a temp table only after INTO",
            ),
            (
                "MERGE TOP (1) INTO #t USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
                "MERGE is not allowed in read-only mode (if it is a column name, write it as [MERGE])",
            ),
            // Its output goes elsewhere only into scratch.
            (
                "MERGE INTO #t USING s ON 1 = 0 WHEN MATCHED THEN DELETE OUTPUT deleted.* INTO dbo.log;",
                "INTO dbo.log would write",
            ),
            // A `THEN` of a CASE is no MERGE action.
            (
                "SELECT CASE WHEN 1 = 1 THEN 1 END\nUPDATE dbo.T SET c = 1",
                "UPDATE dbo.T would write",
            ),
            // No scratch table even after INTO, so the word's own refusal.
            (
                "MERGE ##t USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
                "MERGE is not allowed in read-only mode (if it is a column name, write it as [MERGE])",
            ),
            (
                "MERGE #t.x USING s ON 1 = 0 WHEN MATCHED THEN DELETE;",
                "MERGE is not allowed in read-only mode (if it is a column name, write it as [MERGE])",
            ),
            // MERGE isn't in UNRESERVED_STARTS, so as an argument it ends the argument check's
            // scan, and the main loop refuses it.
            (
                "EXEC sp_autostats N'T', MERGE",
                "MERGE is not allowed in read-only mode (if it is a column name, write it as [MERGE])",
            ),
            // DISABLE stays a blocked word on a temp table too.
            (
                "ALTER INDEX ix ON #t DISABLE",
                "DISABLE is not allowed in read-only mode (if it is a column name, write it as \
                 [DISABLE])",
            ),
        ] {
            assert_eq!(blocked_in_both(sql).reason, reason, "{sql}");
        }
        // A write right after THEN is read as a MERGE action, which the servers take only in a
        // MERGE: anywhere else it is their syntax error (a reserved word in an expression), so
        // nothing of its batch runs.
        allowed_in_both("SELECT CASE WHEN 1 = 1 THEN DELETE FROM dbo.T END");
        // The alias rule still sees an alias named like a temp table (decision 61).
        assert!(
            blocked("MERGE INTO #t USING dbo.s AS #u ON 1 = 0 WHEN MATCHED THEN DELETE; DELETE #u")
                .reason
                .contains("isn't a temp table but an alias")
        );
    }

    // Decision 26(e): impersonation for a read in the CLI; sqlh mcp until its reset test.
    #[test]
    fn execute_as_a_user_or_login_reads_in_the_cli_only() {
        for sql in [
            "EXECUTE AS USER = N'reader'; SELECT * FROM fn_my_permissions(NULL, 'DATABASE'); REVERT;",
            "EXECUTE AS LOGIN = 'reader'\nSELECT 1\nREVERT",
            "EXEC AS USER = N'reader'",
            "execute as user = N'reader' select 1",
        ] {
            allowed(sql);
            let b = check(sql, MCP).expect_err(sql);
            assert_eq!(
                (b.reason, b.advice, b.lifted_by_write),
                (state_reason("EXECUTE AS"), STATE_ADVICE.to_owned(), false),
                "{sql}"
            );
        }
        const FORM: &str = "EXECUTE AS is taken only as EXECUTE AS USER = N'<name>' or LOGIN = \
                            N'<name>'";
        for (sql, reason) in [
            ("EXECUTE AS CALLER", FORM),
            ("EXECUTE AS OWNER", FORM),
            ("EXECUTE AS SELF", FORM),
            ("EXECUTE AS USER = @u", FORM),
            ("EXECUTE AS USER N'u'", FORM),
            ("EXECUTE AS USE\u{200C}R = N'u'", FORM),
            (
                "EXECUTE AS USER = N'u' WITH NO REVERT",
                "EXECUTE AS USER ... WITH keeps the impersonation past a plain REVERT",
            ),
            (
                "DECLARE @c varbinary(8000); EXECUTE AS LOGIN = N'l' WITH COOKIE INTO @c",
                "EXECUTE AS LOGIN ... WITH keeps the impersonation past a plain REVERT",
            ),
            // A common table expression's WITH needs the `;` the advice asks for.
            (
                "EXECUTE AS USER = N'u'\nWITH c AS (SELECT 1 AS a) SELECT a FROM c",
                "EXECUTE AS USER ... WITH keeps the impersonation past a plain REVERT",
            ),
        ] {
            assert_eq!(blocked_in_both(sql).reason, reason, "{sql}");
        }
    }

    // Decision 26(d) as amended by 106: the read `runs_alone` takes, written with other SQL, is
    // sent to run alone; any other KILL keeps the blocked word's refusal.
    #[test]
    fn kill_with_statusonly_among_other_sql_is_sent_to_run_alone() {
        const ALONE: &str = "KILL ... WITH STATUSONLY runs only by itself, once: a \
                             transaction refuses it (error 6115), and other SQL, a repeat or a \
                             compile-only check needs one";
        for sql in [
            "KILL 53 WITH STATUSONLY; SELECT 1",
            "SELECT 1; kill 53 with statusonly",
            "KILL /* the blocker */ 53\nWITH STATUSONLY;;",
        ] {
            assert_eq!(blocked_in_both(sql).reason, ALONE, "{sql}");
            assert_eq!(
                blocked(sql).advice,
                "Run it alone and once, with no other statement or batch, or rerun with \
                 --allow-write to run it as written",
                "{sql}"
            );
        }
        // Alone, but under --check (the run never takes it as alone then): the same reason,
        // with the advice --check gives.
        let under_check = Policy {
            compile_only: true,
            ..READ_ONLY
        };
        let checked = check("KILL 53 WITH STATUSONLY", under_check).expect_err("--check");
        assert_eq!(checked.reason, ALONE);
        for sql in [
            "KILL 53",
            "KILL @spid WITH STATUSONLY",
            "KILL 53 WITH STATUS",
            "KILL STATS JOB 12",
        ] {
            assert!(
                blocked_in_both(sql)
                    .reason
                    .starts_with("KILL is not allowed in read-only mode"),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_reused_session_refuses_the_state_its_reset_is_not_known_to_clear() {
        const AUTOPILOT: &str = "SET AUTOPILOT";
        const IDENTITY: &str = "SET IDENTITY_INSERT";
        const SYMMETRIC: &str = "OPEN SYMMETRIC KEY";
        const MASTER: &str = "OPEN MASTER KEY";
        let cases: &[(&str, u32, &str)] = &[
            ("SET AUTOPILOT ON", 1, AUTOPILOT),
            ("SET AUTOPILOT OFF", 1, AUTOPILOT),
            ("set autopilot on", 1, AUTOPILOT),
            ("SeT aUtOpIlOt On;", 1, AUTOPILOT),
            (";SET AUTOPILOT ON", 1, AUTOPILOT),
            ("SET/**/AUTOPILOT--x\n ON", 1, AUTOPILOT),
            ("SET\n\n  AUTOPILOT\nON", 1, AUTOPILOT),
            ("/* SET NOCOUNT ON */ SET AUTOPILOT ON", 1, AUTOPILOT),
            // The servers take this one list; the rest of these are their errors to give, and
            // refusing them loses nothing.
            ("SET AUTOPILOT, AUTOPILOT ON", 1, AUTOPILOT),
            ("SET AUTOPILOT, NOCOUNT ON", 1, AUTOPILOT),
            ("SET AUTOPILOT", 1, AUTOPILOT),
            ("BEGIN SET AUTOPILOT ON END", 1, AUTOPILOT),
            ("IF 1 = 0 SET AUTOPILOT ON", 1, AUTOPILOT),
            ("SELECT 1;\nSET AUTOPILOT ON", 2, AUTOPILOT),
            ("SELECT 1\nSET NOCOUNT ON\n\nSET AUTOPILOT ON", 4, AUTOPILOT),
            ("UPDATE #t SET a = 1\nSET AUTOPILOT ON", 2, AUTOPILOT),
            ("SET IDENTITY_INSERT #t ON", 1, IDENTITY),
            ("SET IDENTITY_INSERT #t OFF", 1, IDENTITY),
            ("set identity_insert #t on", 1, IDENTITY),
            ("SET IDENTITY_INSERT dbo.T ON", 1, IDENTITY),
            ("SET IDENTITY_INSERT [#t] ON", 1, IDENTITY),
            ("SET IDENTITY_INSERT \"#t\" ON", 1, IDENTITY),
            ("SET IDENTITY_INSERT ..#t ON", 1, IDENTITY),
            ("SET IDENTITY_INSERT tempdb..#t ON", 1, IDENTITY),
            ("SET /*x*/ IDENTITY_INSERT -- y\n #t ON", 1, IDENTITY),
            (
                "CREATE TABLE #t (id int IDENTITY, c int);\nSET IDENTITY_INSERT #t ON;",
                2,
                IDENTITY,
            ),
            (
                "OPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c",
                1,
                SYMMETRIC,
            ),
            (
                "open symmetric key k decryption by certificate c",
                1,
                SYMMETRIC,
            ),
            (
                "OPEN /*a*/ SYMMETRIC --b\n KEY k DECRYPTION BY CERTIFICATE c",
                1,
                SYMMETRIC,
            ),
            (
                "OPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c;\nSELECT DECRYPTBYKEY(s) FROM t",
                1,
                SYMMETRIC,
            ),
            (
                "SELECT 1\nOPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c",
                2,
                SYMMETRIC,
            ),
            ("OPEN MASTER KEY DECRYPTION BY PASSWORD = 'x'", 1, MASTER),
            ("oPeN mAsTeR kEy DECRYPTION BY PASSWORD = 'x'", 1, MASTER),
            (
                "SELECT 1;\n\nOPEN MASTER KEY DECRYPTION BY PASSWORD = 'x'",
                3,
                MASTER,
            ),
        ];
        for (sql, line, what) in cases {
            for policy in [MCP, MCP_CHECK] {
                let b = check(sql, policy).expect_err(&format!("should be refused: {sql}"));
                assert_eq!(
                    (b.line, b.reason.as_str()),
                    (*line, state_reason(what).as_str()),
                    "{sql:?}"
                );
                assert_eq!(b.advice_for(Some(&WritesOff::Mcp)), STATE_ADVICE, "{sql:?}");
            }
            // The CLI keeps them, whatever else applies to the run.
            allowed(sql);
            for writes in [false, true] {
                for compile_only in [false, true] {
                    let cli = Policy {
                        writes,
                        compile_only,
                        reused_session: false,
                        lock_timeout: 10,
                        snapshot: false,
                    };
                    assert_eq!(check(sql, cli), Ok(()), "{sql:?}, {cli:?}");
                }
            }
        }
    }

    // Each of these leaves nothing the reset isn't known to clear, or is no statement at all, so
    // refusing it would be a false refusal of a legal read. `autopilot` isn't a reserved word.
    #[test]
    fn a_reused_session_allows_what_only_looks_like_that_state() {
        for sql in [
            // A column or variable, not the option: the servers ran `=`, `+=` and `.modify` on #t.
            "UPDATE #t SET autopilot = 1",
            "UPDATE #t SET autopilot=1, a = 2",
            "UPDATE #t SET a = 2, autopilot = 1",
            "UPDATE #t SET autopilot += 3",
            "UPDATE #t SET autopilot.modify('delete /a')",
            "UPDATE @t SET autopilot.x = 1",
            "DECLARE @autopilot int; SET @autopilot = 1",
            "SELECT autopilot, identity_insert = 1 FROM dbo.T",
            "SELECT [SET] autopilot FROM dbo.T",
            "SELECT [OPEN] master FROM dbo.T",
            // Not the statement: quoted, a string, a comment.
            "SELECT 'SET AUTOPILOT ON', N'OPEN MASTER KEY', 'SET IDENTITY_INSERT #t ON'",
            "SELECT 1 -- SET AUTOPILOT ON\n/* OPEN SYMMETRIC KEY k */",
            // What the reset is shown to clear, or the setup sets again.
            "SET NOCOUNT ON",
            "SET ROWCOUNT 2",
            "SET STATISTICS IO, TIME ON",
            "SET SHOWPLAN_XML ON",
            "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            "SET DEADLOCK_PRIORITY LOW",
            // A cursor, which the reset is shown to close, whatever it is called.
            "OPEN c",
            "OPEN GLOBAL c",
            "OPEN [master]",
            "OPEN [symmetric]",
            "OPEN [key]",
            "OPEN GLOBAL [key]",
            // Closing a key leaves none open, and decision 30(e) names only the opening.
            "CLOSE SYMMETRIC KEY k",
            "CLOSE ALL SYMMETRIC KEYS",
            "CLOSE MASTER KEY",
            "CLOSE c",
            // The servers' errors (102, 156, 1067 on both): nothing they could leave.
            "SET [AUTOPILOT] ON",
            "SET \"AUTOPILOT\" ON",
            "SET NOCOUNT, AUTOPILOT ON",
            "OPEN [SYMMETRIC] KEY k DECRYPTION BY CERTIFICATE c",
            "OPEN SYMMETRIC [KEY] k DECRYPTION BY CERTIFICATE c",
            "OPEN [MASTER] KEY DECRYPTION BY PASSWORD = 'x'",
        ] {
            assert_eq!(check(sql, MCP), Ok(()), "{sql:?}");
        }
    }

    // The new check adds refusals and takes none away, and the earliest keyword's stays first.
    #[test]
    fn the_session_state_refusal_takes_its_place_in_the_text() {
        const AUTOPILOT: &str = "SET AUTOPILOT ON";
        let reason = state_reason("SET AUTOPILOT");
        let first = |sql: &str| check(sql, MCP).expect_err("refused");
        let b = first(&format!("DELETE dbo.T\n{AUTOPILOT}"));
        assert_eq!((b.line, b.reason.as_str()), (1, "DELETE dbo.T would write"));
        let b = first(&format!("{AUTOPILOT}\nDELETE dbo.T"));
        assert_eq!((b.line, b.reason.as_str()), (1, reason.as_str()));
        let b = first(&format!("DELETE TOP (SELECT 1) FROM #t\n{AUTOPILOT}"));
        assert_eq!((b.line, b.reason.as_str()), (2, reason.as_str()));
        let b = first(&format!("WAITFOR DELAY '00:00:01'\n{AUTOPILOT}"));
        assert!(
            b.reason.starts_with("WAITFOR is not allowed"),
            "{}",
            b.reason
        );
        for (sql, reason) in [
            (
                "ALTER MASTER KEY REGENERATE",
                "ALTER MASTER KEY would write",
            ),
            ("DROP MASTER KEY", "DROP MASTER KEY would write"),
            (
                "CREATE SYMMETRIC KEY k WITH ALGORITHM = AES_256",
                "CREATE SYMMETRIC KEY would write",
            ),
            ("UPDATE dbo.T SET autopilot = 1", "UPDATE dbo.T would write"),
        ] {
            assert_eq!(first(sql).reason, reason, "{sql:?}");
            assert_eq!(blocked(sql).reason, reason, "{sql:?}");
        }
    }

    // A few tokens read per `SET` or `OPEN`, whatever follows and however many there are, and
    // the budget stands behind them as it does for the other lookups.
    #[test]
    fn looking_for_session_state_takes_linear_work() {
        let work_in_mcp = |sql: &str| {
            let work = Work::new(sql, WORK_BASE, WORK_PER_BYTE);
            let result = Guard {
                sql,
                work: &work,
                compile_only: false,
                reused_session: true,
                lock_timeout: 10,
                snapshot: false,
            }
            .check_writes();
            assert_eq!(result, Ok(()), "{}", &sql[..20]);
            work.used.get()
        };
        let n = 100_000;
        for (statement, most) in [
            ("SET ", 5),
            ("SET AUTOPILOT = ", 10),
            ("OPEN ", 4),
            ("OPEN MASTER ", 7),
            ("OPEN c\n", 5),
            ("UPDATE #t SET autopilot = 1\n", 18),
        ] {
            let sql = statement.repeat(n);
            let used = work_in_mcp(&sql);
            assert!(used < most * n as u64, "{statement:?}: {used}");
        }
        let spent = check_within("SET AUTOPILOT ON", MCP, 0, 0).expect_err("refused");
        assert!(spent.reason.contains("too complex"), "{}", spent.reason);
    }

    // Each of these reads, or is the server's to refuse; none is decision 30(d)'s call.
    #[test]
    fn stats_calls_that_are_not_the_wildcard_scan_are_allowed() {
        for sql in [
            // A mode that doesn't scan: the rewrite the refusal offers.
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'LIMITED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, N'limited')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, NULL)",
            "SELECT * FROM sys.dm_db_index_physical_stats(DEFAULT, DEFAULT, DEFAULT, DEFAULT, DEFAULT)",
            // A database named: the other rewrite.
            "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, 'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(N'Sales'), OBJECT_ID(N'dbo.T'), \
             NULL, NULL, 'SAMPLED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(7, NULL, NULL, NULL, 'DETAILED')",
            "SELECT * FROM sys.databases AS d CROSS APPLY \
             sys.dm_db_index_physical_stats(d.database_id, NULL, NULL, NULL, 'DETAILED')",
            // A variable can't be seen (E3): DESIGN.md §7 says so.
            "DECLARE @m sysname = N'DETAILED';\nSELECT * FROM \
             sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, @m)",
            "DECLARE @d int = NULL;\nSELECT * FROM sys.dm_db_index_physical_stats(@d, NULL, NULL, \
             NULL, 'DETAILED')",
            // Nor can an expression.
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DET' + 'AILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL + 1, NULL, NULL, NULL, 'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(CAST(NULL AS int), 1, 1, 1, 'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(N'typo'), 1, 1, 1, 'DETAILED')",
            // A column called NULL, or a mode that is no mode.
            "SELECT * FROM t CROSS APPLY sys.dm_db_index_physical_stats([NULL], 1, 1, 1, 'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, [DETAILED])",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, ' DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILEDX')",
            // Too few or too many arguments, or none, or a call never closed: the server's error.
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL)",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL)",
            "SELECT * FROM sys.dm_db_index_physical_stats()",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILED', 1)",
            "SELECT * FROM sys.dm_db_index_physical_stats",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILED'",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILED",
            // Text, not a call.
            "SELECT 1 -- sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
            "SELECT 1 /* sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED') */",
            "SELECT 'sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, ''DETAILED'')'",
            "EXEC sp_describe_first_result_set N'SELECT * FROM \
             sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, ''DETAILED'')'",
            // Other names. The server has no function by the first three (error 208), so one by
            // that name is someone's own.
            "SELECT * FROM dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
            "SELECT * FROM dbo.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
            "SELECT * FROM master..dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
            "SELECT * FROM sys.dm_db_index_operational_stats(NULL, NULL, NULL, NULL)",
            "SELECT * FROM sys.other(NULL, NULL, NULL, NULL, 'DETAILED')",
            "SELECT sys, [sys], s.sys, [sys].x FROM t AS sys",
        ] {
            allowed(sql);
        }
        // The classifier's other rules still hold past a call it lets by.
        assert_eq!(
            blocked(
                "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(), 1, 1, 1, 'LIMITED')\n\
                 DELETE dbo.T"
            )
            .reason,
            "DELETE dbo.T would write"
        );
    }

    // It lives in the write classifier: --check runs that, and a run with writes allowed doesn't
    // (DESIGN.md §7).
    #[test]
    fn the_wildcard_stats_call_is_a_read_only_runs_refusal() {
        let sql = "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILED')";
        let check_only = Policy {
            writes: false,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        assert_eq!(check(sql, check_only).unwrap_err().reason, STATS_DETAILED);
        for writes in [
            Policy {
                writes: true,
                compile_only: false,
                reused_session: false,
                lock_timeout: 10,
                snapshot: false,
            },
            Policy {
                writes: true,
                compile_only: true,
                reused_session: false,
                lock_timeout: 10,
                snapshot: false,
            },
        ] {
            assert_eq!(check(sql, writes), Ok(()), "{writes:?}");
        }
    }

    // The earliest keyword's refusal, here as everywhere, with a `TOP (` clause open too.
    #[test]
    fn the_wildcard_stats_refusal_takes_its_place_in_the_text() {
        const CALL: &str = "sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'DETAILED')";
        let b = blocked(&format!("DELETE dbo.T\nSELECT * FROM {CALL}"));
        assert_eq!((b.line, b.reason.as_str()), (1, "DELETE dbo.T would write"));
        let b = blocked(&format!("SELECT * FROM {CALL}\nDELETE dbo.T"));
        assert_eq!((b.line, b.reason.as_str()), (1, STATS_DETAILED));
        // A write whose target comes after the call starts earlier in the text, so it comes first.
        let b = blocked(&format!("DELETE TOP (SELECT 1 FROM {CALL}) FROM dbo.T"));
        assert_eq!((b.line, b.reason.as_str()), (1, "DELETE dbo.T would write"));
        // A write that passes leaves the call to be refused when the clause closes.
        let b = blocked(&format!("DELETE TOP (SELECT 1 FROM {CALL}) FROM #t"));
        assert_eq!((b.line, b.reason.as_str()), (1, STATS_DETAILED));
    }

    // The bounds under decision 30(d)'s lookahead: `read_stats_call` says why these hold.
    #[test]
    fn reading_stats_calls_takes_linear_work() {
        // The real shape, about 8 MB of it: one bounded scan a call, on top of the pass.
        for call in [
            "DB_ID(), NULL, NULL, NULL, 'DETAILED'",
            "NULL, NULL, NULL, NULL, 'LIMITED'",
        ] {
            let n = 100_000;
            let sql = format!("SELECT * FROM sys.dm_db_index_physical_stats({call});\n").repeat(n);
            allowed(&sql);
            assert!(work_of(&sql) < 60 * n as u64, "{call}: {}", work_of(&sql));
        }
        // A refusal after all of that is found, on its own line.
        let sql = format!(
            "{}SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'SAMPLED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, 1, 1, 1, 'LIMITED')\n"
                .repeat(100_000)
        );
        let b = blocked(&sql);
        assert_eq!((b.line, b.reason.as_str()), (100_001, STATS_SAMPLED));

        // Unclosed calls, each with the next in its arguments: the quadratic shape, cut off by
        // the first call's scan, however long the input is.
        let open = "sys.dm_db_index_physical_stats(NULL, ";
        let too_deep = format!(
            "this input is too complex for the read-only check: the arguments of \
             sys.dm_db_index_physical_stats name it more than {MAX_STATS_NAMED} times"
        );
        for n in [MAX_STATS_NAMED + 2, 1_000, 100_000, 250_000] {
            let sql = format!("SELECT * FROM {}", open.repeat(n));
            let b = blocked(&sql);
            assert_eq!((b.line, b.reason.as_str()), (1, too_deep.as_str()), "{n}");
            assert!(b.advice.contains("--allow-write"), "{}", b.advice);
            assert!(work_of(&sql) < 100, "{n}: {}", work_of(&sql));
        }
        // At the limit they pass, and a long tail costs each scan one read a token at most.
        let nested = format!("SELECT * FROM {}", open.repeat(MAX_STATS_NAMED + 1));
        allowed(&nested);
        let scans = MAX_STATS_NAMED as u64 + 1;
        for n in [10_000, 50_000, 100_000] {
            let sql = format!("{nested}{}", "1 + ".repeat(n));
            allowed(&sql);
            let tokens = 2 * n as u64;
            let main_pass = tokens;
            assert!(
                work_of(&sql) <= scans * tokens + main_pass + 1_000,
                "{n}: {}",
                work_of(&sql)
            );
        }
        // The budget stands behind all this.
        let sql = format!("{nested}{}", "1 + ".repeat(100_000));
        let b = check_within(&sql, READ_ONLY, 1_000, 0).expect_err("over the budget");
        assert!(b.reason.contains("token reads"), "{}", b.reason);

        // A literal's parentheses are read by one scan, since the next call's `sys` stops it, in
        // the first argument and in the fifth.
        let n = 100_000;
        let sql = "sys.dm_db_index_physical_stats((((((((".repeat(n);
        let sql = format!("SELECT * FROM {sql}");
        allowed(&sql);
        assert!(work_of(&sql) < 30 * n as u64, "{}", work_of(&sql));
        let sql = "sys.dm_db_index_physical_stats(NULL, 1, 1, 1, (((((((( ".repeat(n);
        let sql = format!("SELECT * FROM {sql}");
        allowed(&sql);
        assert!(work_of(&sql) < 60 * n as u64, "{}", work_of(&sql));
        // So are a number's signs.
        let sql = format!(
            "SELECT * FROM {}",
            "sys.dm_db_index_physical_stats(- + - + ".repeat(n)
        );
        allowed(&sql);
        assert!(work_of(&sql) < 30 * n as u64, "{}", work_of(&sql));
        // A mention of `sys` alone costs no lookahead.
        let sql = format!("SELECT {}", "sys.sys.".repeat(n));
        allowed(&sql);
        assert!(work_of(&sql) < 5 * n as u64, "{}", work_of(&sql));
    }

    #[test]
    fn sp_spaceused_update_usage_is_blocked() {
        allowed("EXEC sp_spaceused");
        allowed("EXEC sp_spaceused N'dbo.T'");
        allowed("EXEC sp_spaceused @objname = N'dbo.T'");
        allowed("EXEC sp_spaceused N'dbo.T', @oneresultset = 1");
        allowed("EXEC sp_spaceused N'dbo.T'; SELECT 1, 2");
        allowed("EXEC sp_spaceused N'dbo.T'\nSELECT 1, 2");
        for sql in [
            "EXEC sys.sp_spaceused N'dbo.T', N'true'",
            "EXEC sp_spaceused @objname = N'dbo.T', @updateusage = 'true'",
            "EXEC sp_spaceused @updateusage = N'true'",
            "EXEC sp_spaceused NULL, 'true'",
            // A procedure number, and a bare value spelled like an unreserved statement
            // keyword, are read past (found in review, 2026-10-23).
            "EXEC sp_spaceused;1 N'dbo.T', 'true'",
            "EXEC sp_spaceused ; 1 @updateusage = 'true'",
            "EXEC sp_spaceused Move, 'true'",
            "EXEC sp_spaceused @objname = Move, @updateusage = 'true'",
        ] {
            assert!(blocked(sql).reason.contains("UPDATEUSAGE"), "{sql}");
        }
        allowed("EXEC sp_spaceused;1 N'dbo.T'");
    }

    // PLAN.md Phase 6, the interim step: the error log, registry reads, drives, version and
    // the configuration listing, each named exactly; the writing neighbours stay blocked.
    #[test]
    fn diagnostic_extended_procedures_are_allowed_by_exact_name() {
        for sql in [
            "EXEC xp_readerrorlog",
            "EXEC xp_readerrorlog 0, 1, N'Login failed', NULL, NULL, NULL, N'desc'",
            "EXEC sys.xp_readerrorlog 1, 2",
            "EXEC master.dbo.xp_readerrorlog 0, 1, N'error'",
            "EXEC master.sys.xp_readerrorlog",
            "EXEC master..xp_readerrorlog",
            "EXEC [master].[sys].[xp_readerrorlog] 0",
            "xp_readerrorlog 0, 1",
            "EXEC sp_readerrorlog",
            "EXEC sys.sp_readerrorlog 1, 1, N'deadlock'",
            "EXEC sp_enumerrorlogs 1",
            "EXEC master.sys.sp_enumerrorlogs",
            "sp_readerrorlog",
            "DECLARE @dir nvarchar(4000);\n\
             EXEC master.dbo.xp_instance_regread N'HKEY_LOCAL_MACHINE',\n\
             N'Software\\Microsoft\\MSSQLServer\\MSSQLServer', N'BackupDirectory', @dir OUTPUT;\n\
             SELECT @dir",
            "EXEC @rc = sys.xp_instance_regread N'HKEY_LOCAL_MACHINE', N'k', N'v'",
            "EXEC xp_fixeddrives",
            "EXEC master.sys.xp_fixeddrives",
            "EXEC xp_msver",
            "EXEC xp_msver N'ProductVersion'",
            "EXEC sp_configure",
            "EXEC sp_configure 'max server memory (MB)'",
            "EXEC sys.sp_configure @configname = N'max degree of parallelism'",
            "EXEC sp_configure N'cost threshold for parallelism'; SELECT 1, 2",
            "EXEC sp_configure\nSELECT 1, 2",
            "EXEC sp_configure; THROW 50000, N'stop', 1",
            "EXEC sp_configure;1",
            "EXEC sp_configure;1 N'max server memory (MB)'",
            "CREATE TABLE #log (d datetime, p nvarchar(50), t nvarchar(max));\n\
             INSERT INTO #log EXEC xp_readerrorlog 0, 1;\n\
             SELECT TOP (20) * FROM #log ORDER BY d DESC",
        ] {
            allowed(sql);
        }
        // Neighbours that write, run commands or read any key stay blocked, as do names that
        // only share a prefix with an allowed one.
        for (sql, what) in [
            ("EXEC xp_cmdshell 'dir'", "EXEC xp_cmdshell"),
            (
                "EXEC master.dbo.xp_instance_regwrite N'HKEY_LOCAL_MACHINE', N'k', N'v', N'REG_SZ', N'x'",
                "EXEC master.dbo.xp_instance_regwrite",
            ),
            (
                "EXEC xp_regwrite N'HKEY_LOCAL_MACHINE', N'k', N'v', N'REG_SZ', N'x'",
                "EXEC xp_regwrite",
            ),
            (
                "EXEC xp_regdeletevalue N'HKEY_LOCAL_MACHINE', N'k', N'v'",
                "EXEC xp_regdeletevalue",
            ),
            (
                "EXEC xp_regread N'HKEY_LOCAL_MACHINE', N'k', N'v'",
                "EXEC xp_regread",
            ),
            ("EXEC xp_readerrorlogs", "EXEC xp_readerrorlogs"),
            ("EXEC xp_readerror", "EXEC xp_readerror"),
            ("EXEC sp_configure_peer", "EXEC sp_configure_peer"),
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                format!(
                    "{what} isn't on sqlh's list of read-only procedures, so sqlh can't tell \
                     what it does"
                ),
                "{sql}"
            );
        }
        // Only the local system procedure counts, as for the sp_ ones.
        for sql in [
            "EXEC dbo.xp_readerrorlog",
            "EXEC otherdb.dbo.xp_readerrorlog",
            "EXEC Lnk.master.dbo.xp_readerrorlog",
            "Lnk.master.sys.xp_readerrorlog 0, 1",
            "EXEC tools.sp_configure",
        ] {
            assert!(
                blocked(sql)
                    .reason
                    .contains("only a bare, sys. or master. name"),
                "{sql}"
            );
        }
        // Stacked statements are each checked: an allowed call doesn't carry a write.
        for (sql, line) in [
            ("EXEC xp_readerrorlog 0, 1; DELETE dbo.T", 1),
            ("EXEC xp_msver\nUPDATE dbo.T SET x = 1", 2),
            ("EXEC sp_readerrorlog\nEXEC xp_cmdshell 'dir'", 2),
            ("EXEC xp_fixeddrives; EXEC sp_configure\nRECONFIGURE", 2),
        ] {
            assert_eq!(blocked(sql).line, line, "{sql}");
        }
    }

    #[test]
    fn sp_configure_with_a_value_is_blocked() {
        for sql in [
            "EXEC sp_configure 'show advanced options', 1",
            "EXEC sys.sp_configure N'max server memory (MB)', 4096; RECONFIGURE",
            "EXEC sp_configure @configname = N'xp_cmdshell', @configvalue = 1",
            "EXEC sp_configure @configvalue = 0",
            "EXEC master.dbo.sp_configure NULL, 1",
            "sp_configure 'max degree of parallelism', 4",
            // The procedure number (`name;number`): its arguments follow it.
            "EXEC sp_configure;1 'show advanced options', 1",
            "sp_configure;1 'show advanced options', 1",
            "EXEC master.dbo.sp_configure ;1 @configvalue = 1",
            "EXEC sp_configure /* n */ ; /* n */ 1 'x', 1",
            // A bare value spelled like a statement keyword T-SQL doesn't reserve.
            "EXEC sp_configure GET, 1",
            "EXEC sp_configure throw, 1",
            "EXEC sp_configure GET, @configvalue = 1",
            "EXEC sp_configure @configname = MOVE, @configvalue = 1",
            "EXEC sp_configure send, 1",
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                "sp_configure with @configvalue (named, or as the second argument) changes a \
                 server setting",
                "{sql}"
            );
            assert_eq!(
                b.advice,
                "Read sys.configurations to see every setting, advanced ones too, or rerun \
                 with --allow-write",
                "{sql}"
            );
        }
        let parens = "(".repeat(MAX_ARG_PARENS);
        assert_eq!(
            blocked(&format!("EXEC sp_configure {parens}(")).reason,
            format!(
                "this input is too complex for the read-only check: the arguments of \
                 sp_configure have more than {MAX_ARG_PARENS} parentheses"
            )
        );
    }

    // Decision 45: a batch gets the longer count when a stopped count could cancel output from
    // a later statement. It may say yes where nothing would be lost (the cost is a longer
    // count), never no where something would.
    #[test]
    fn several_outputs_counts_the_statements_a_stop_could_cancel() {
        for sql in [
            // The client's case: three queries, no GO.
            "SELECT * FROM dbo.Account; SELECT 'second statement ran'; SELECT COUNT(*) FROM t",
            "SELECT a FROM t SELECT b FROM u",
            "select a from t\nselect b from u",
            // A procedure can return several results.
            "EXEC sp_helpdb",
            "EXECUTE dbo.p @a = 1",
            "sp_helpdb",
            "[dbo].[p]",
            "SET NOCOUNT ON; EXEC sp_who2",
            // Messages count too.
            "SELECT * FROM t; PRINT 'done'",
            "SELECT * FROM t\nRAISERROR('x', 10, 1)",
            "DBCC TRACESTATUS; SELECT 1",
            // Both branches, either may run after the other's statements.
            "IF @x = 1 SELECT a FROM t ELSE SELECT b FROM t",
            "BEGIN TRY SELECT a FROM t END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH",
            "WHILE @i < 3 BEGIN SELECT @i; SET @i += 1 END; SELECT 2",
            // A loop repeats its one SELECT: a stop in one pass cancels the passes after it.
            "DECLARE @i int = 0; WHILE @i < 3 BEGIN SELECT * FROM t; SET @i += 1; END",
            "again: SELECT * FROM t; IF @@ROWCOUNT > 0 GOTO again",
            // A second CTE statement is a second statement.
            "WITH c AS (SELECT 1 AS a) SELECT * FROM c; WITH d AS (SELECT 2 AS b) SELECT * FROM d",
            "SELECT 1; WITH c AS (SELECT 1 AS a) SELECT * FROM c",
            // A hint's WITH starts nothing, but what follows the statement still counts.
            "SELECT * FROM t WITH (NOLOCK) SELECT 2",
            "SELECT * FROM t WHERE x IN (1, 2) SELECT 2",
            // Over-counting is allowed: the assignment returns nothing, but costs only a count.
            "DECLARE @n int; SELECT @n = COUNT(*) FROM t; SELECT * FROM t",
            "INSERT #t SELECT a FROM t; SELECT * FROM #t",
            // A query in parentheses is a statement too.
            "(SELECT a FROM t); SELECT b FROM u",
            "SELECT b FROM u; (SELECT a FROM t)",
            // R48: options that add output to every query after them, and DBCC commands, whose
            // results come several to a statement (SHOW_STATISTICS: header, density,
            // histogram).
            "SET STATISTICS XML ON; SELECT * FROM t",
            "SET STATISTICS PROFILE ON\nSELECT * FROM t",
            "set statistics io, time on; select * from t",
            "SET SHOWPLAN_XML ON",
            "SET STATISTICS XML OFF; SELECT * FROM t",
            "DBCC SHOW_STATISTICS ('dbo.t', 'ix_t')",
            "DBCC SHOW_STATISTICS ('dbo.t', 'ix_t') WITH HISTOGRAM",
        ] {
            assert!(several_outputs(sql), "{sql}");
        }
        for sql in [
            "SELECT * FROM t",
            "SELECT a FROM t;",
            "SET NOCOUNT ON; SELECT * FROM t",
            "DECLARE @d date = GETDATE(); SELECT * FROM t WHERE d < @d",
            "USE msdb; SELECT * FROM dbo.sysjobhistory",
            "DECLARE @x int = (SELECT COUNT(*) FROM t); SELECT * FROM u",
            "SELECT * FROM t WITH (NOLOCK)",
            "SELECT TOP (5) WITH TIES a FROM t ORDER BY a",
            "SELECT a, COUNT(*) FROM t GROUP BY a WITH ROLLUP",
            "WITH c AS (SELECT 1 AS a) SELECT * FROM c",
            "WITH c (a) AS (SELECT 1), d AS (SELECT 2 AS b) SELECT * FROM c, d",
            "SELECT a FROM t UNION SELECT a FROM u",
            "SELECT a FROM t UNION ALL SELECT a FROM u EXCEPT SELECT a FROM v",
            "SELECT a FROM t INTERSECT (SELECT a FROM u)",
            "(SELECT a FROM t) UNION (SELECT a FROM u)",
            "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)",
            "IF @x = 1 SELECT a FROM t",
            "SELECT 'EXEC p; SELECT 2' AS s -- SELECT 3",
            "/* SELECT 1 */ SELECT 2",
            "label: SELECT 1",
            "SET NOCOUNT ON; SET LOCK_TIMEOUT 0; SELECT * FROM t",
            "SELECT 'SET STATISTICS XML ON' AS s",
            "",
        ] {
            assert!(!several_outputs(sql), "{sql}");
        }
    }

    // Decision 30(a). The forms were each run on SQL Server 2016 and 2025: what they accept as a
    // hint counts, and what they read as a name doesn't.
    #[test]
    fn uncommitted_reads_finds_what_the_server_takes_as_a_hint() {
        const NONE: UncommittedReads = UncommittedReads {
            nolock: false,
            readuncommitted: false,
            isolation: false,
        };
        const NOLOCK: UncommittedReads = UncommittedReads {
            nolock: true,
            ..NONE
        };
        const HINT: UncommittedReads = UncommittedReads {
            readuncommitted: true,
            ..NONE
        };
        const SET: UncommittedReads = UncommittedReads {
            isolation: true,
            ..NONE
        };
        for (sql, expected) in [
            // WITH, in any case and any place in its list.
            ("SELECT * FROM t WITH (NOLOCK)", NOLOCK),
            ("select * from t with(nolock)", NOLOCK),
            ("SELECT * FROM t WITH (READUNCOMMITTED)", HINT),
            ("SELECT * FROM dbo.t AS a WITH (INDEX(1), NOLOCK)", NOLOCK),
            ("SELECT * FROM t WITH (NOLOCK, INDEX(1))", NOLOCK),
            ("SELECT * FROM t WITH (NOLOCK INDEX(1))", NOLOCK),
            ("SELECT * FROM t WITH (INDEX(1) NOLOCK)", NOLOCK),
            ("SELECT * FROM t WITH /* c */ ( -- d\n NOLOCK )", NOLOCK),
            ("SELECT * FROM a JOIN b WITH (NOLOCK) ON 1 = 1", NOLOCK),
            ("SELECT * FROM t CROSS APPLY u WITH (NOLOCK)", NOLOCK),
            ("IF EXISTS (SELECT 1 FROM t WITH (NOLOCK)) SELECT 1", NOLOCK),
            ("DECLARE c CURSOR FOR SELECT a FROM t WITH (NOLOCK)", NOLOCK),
            ("UPDATE #t SET a = 1 FROM u WITH (NOLOCK)", NOLOCK),
            ("MERGE #t USING s WITH (NOLOCK) ON 1 = 0", NOLOCK),
            // Without WITH: alone in its parentheses, on a table or its alias.
            ("SELECT * FROM t (NOLOCK)", NOLOCK),
            ("SELECT * FROM t(nolock)", NOLOCK),
            ("SELECT * FROM t (READUNCOMMITTED)", HINT),
            ("SELECT * FROM dbo.t (NOLOCK)", NOLOCK),
            ("SELECT * FROM master..t (NOLOCK)", NOLOCK),
            ("SELECT * FROM [dbo].[t] [a] (NOLOCK)", NOLOCK),
            ("SELECT * FROM #t (NOLOCK)", NOLOCK),
            ("SELECT * FROM t a (NOLOCK)", NOLOCK),
            ("SELECT * FROM t AS a (NOLOCK)", NOLOCK),
            ("SELECT * FROM t ([NOLOCK])", NOLOCK),
            ("SELECT * FROM t (\"NOLOCK\")", NOLOCK),
            ("SELECT * FROM nolock (NOLOCK)", NOLOCK),
            ("SELECT * FROM t nolock (NOLOCK)", NOLOCK),
            ("SELECT * FROM a JOIN b (NOLOCK) ON 1 = 1", NOLOCK),
            (
                "SELECT * FROM a LEFT HASH JOIN b c (NOLOCK) ON 1 = 1",
                NOLOCK,
            ),
            ("SELECT * FROM (a (NOLOCK) JOIN b ON 1 = 1)", NOLOCK),
            ("SELECT * FROM (SELECT * FROM t (NOLOCK)) AS d", NOLOCK),
            ("MERGE #t USING s (NOLOCK) ON 1 = 0", NOLOCK),
            ("MERGE #t USING s a (NOLOCK) ON 1 = 0", NOLOCK),
            // A comma goes on to the next table, past an alias or another's hint.
            ("SELECT * FROM a, b (NOLOCK)", NOLOCK),
            ("SELECT * FROM a x, b y (NOLOCK)", NOLOCK),
            ("SELECT * FROM a (ROWLOCK), b (NOLOCK)", NOLOCK),
            ("SELECT * FROM a (ROWLOCK) x, b (NOLOCK)", NOLOCK),
            ("SELECT * FROM a (ROWLOCK) AS x, b (NOLOCK)", NOLOCK),
            ("SELECT * FROM a WITH (ROWLOCK), b (NOLOCK)", NOLOCK),
            ("SELECT * FROM a x WITH (ROWLOCK), b (NOLOCK)", NOLOCK),
            (
                "DECLARE @a TABLE (i int); SELECT * FROM @a, b (NOLOCK)",
                NOLOCK,
            ),
            // The level, however it is spaced.
            ("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED", SET),
            ("set tran isolation level read uncommitted; select 1", SET),
            (
                "SET TRANSACTION /* a */ ISOLATION LEVEL READ -- b\n UNCOMMITTED",
                SET,
            ),
            // All of them, however many times.
            (
                "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; \
                 SELECT * FROM a WITH (NOLOCK), b (NOLOCK), c WITH (READUNCOMMITTED)",
                UncommittedReads {
                    nolock: true,
                    readuncommitted: true,
                    isolation: true,
                },
            ),
            // A name, a string or a comment.
            ("SELECT nolock FROM t", NONE),
            ("SELECT 1 AS nolock", NONE),
            ("SELECT 1 AS readuncommitted", NONE),
            ("SELECT t.nolock FROM t ORDER BY nolock", NONE),
            ("SELECT [NOLOCK] FROM t", NONE),
            ("SELECT 'WITH (NOLOCK)', N'(NOLOCK)' FROM t", NONE),
            ("SELECT 1 -- FROM t WITH (NOLOCK)\nFROM t", NONE),
            ("SELECT 1 /* FROM t (NOLOCK) */ FROM t", NONE),
            (
                "SELECT 'SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED'",
                NONE,
            ),
            // An alias, which leaves the read committed.
            ("SELECT * FROM t nolock", NONE),
            ("SELECT * FROM t AS nolock", NONE),
            ("SELECT * FROM nolock", NONE),
            ("SELECT * FROM t nolock WHERE 1 = 1", NONE),
            (
                "SELECT * FROM a nolock JOIN b readuncommitted ON 1 = 1",
                NONE,
            ),
            ("SELECT * FROM a nolock, b readuncommitted", NONE),
            // A column in parentheses, where no table is being named.
            ("SELECT (nolock) FROM t", NONE),
            ("SELECT ISNULL(nolock, 0) FROM t", NONE),
            ("SELECT COUNT(nolock), f (nolock) FROM t", NONE),
            ("SELECT * FROM t WHERE (nolock) = 1", NONE),
            ("SELECT * FROM t x WHERE (nolock) = 1", NONE),
            ("SELECT * FROM t WHERE a IN (nolock)", NONE),
            ("SELECT * FROM t GROUP BY (nolock)", NONE),
            ("SELECT * FROM t ORDER BY a, (nolock)", NONE),
            ("SELECT * FROM t x ORDER BY a, f (nolock)", NONE),
            ("SELECT * FROM a JOIN b ON (nolock) = 1", NONE),
            ("SELECT a FROM t UNION (SELECT nolock FROM u)", NONE),
            ("SELECT * FROM t SELECT (nolock)", NONE),
            ("SELECT * FROM t IF (nolock) = 1 PRINT 1", NONE),
            ("SELECT * FROM t WHILE (nolock) = 1 PRINT 1", NONE),
            ("SELECT * FROM t OPTION (nolock)", NONE),
            ("SELECT * FROM t PIVOT (MAX(a) FOR b IN (nolock)) p", NONE),
            ("SELECT * FROM t TABLESAMPLE (nolock)", NONE),
            // A column list.
            ("CREATE TABLE #t (nolock int)", NONE),
            ("INSERT #t (nolock) SELECT 1", NONE),
            ("INSERT INTO #t (nolock) VALUES (1)", NONE),
            ("CREATE INDEX i ON #t (nolock)", NONE),
            ("WITH c (nolock) AS (SELECT 1) SELECT nolock FROM c", NONE),
            ("SELECT * FROM (VALUES (1)) v(nolock)", NONE),
            ("SELECT * FROM (VALUES (1)) AS v (nolock)", NONE),
            ("SELECT * FROM (SELECT 1 AS a) d (nolock)", NONE),
            ("SELECT * FROM (SELECT 1 AS a) AS d (nolock)", NONE),
            ("SELECT * FROM f(1) a (nolock)", NONE),
            ("SELECT * FROM f(1) AS a (nolock)", NONE),
            // A function's arguments: the server takes no list without WITH, and after APPLY the
            // left side's column is the usual reading.
            ("SELECT * FROM f(1, nolock)", NONE),
            ("SELECT * FROM f(a, nolock)", NONE),
            ("SELECT * FROM f(nolock, 1)", NONE),
            ("SELECT * FROM t (ROWLOCK, NOLOCK)", NONE),
            ("SELECT * FROM t CROSS APPLY f(nolock)", NONE),
            ("SELECT * FROM t OUTER APPLY dbo.f(nolock) x", NONE),
            // What else WITH ( opens.
            ("SELECT * FROM t WITH (INDEX = nolock)", NONE),
            ("SELECT * FROM t WITH (INDEX(nolock))", NONE),
            ("SELECT * FROM t WITH (INDEX = (nolock))", NONE),
            ("SELECT * FROM t WITH (FORCESEEK(nolock(a)))", NONE),
            ("SELECT * FROM OPENJSON(@j) WITH (nolock int)", NONE),
            (
                "SELECT * FROM OPENJSON(@j) WITH (a int, nolock int '$.x')",
                NONE,
            ),
            (
                "SELECT * FROM OPENJSON(@j) WITH (nolock nvarchar(9), b int)",
                NONE,
            ),
            ("CREATE INDEX i ON #t (a) WITH (nolock = ON)", NONE),
            ("WITH XMLNAMESPACES ('u' AS nolock) SELECT 1", NONE),
            ("EXEC sp_help WITH RESULT SETS ((nolock int))", NONE),
            // A statement that only stores its text.
            ("CREATE VIEW v AS SELECT * FROM t WITH (NOLOCK)", NONE),
            ("create or alter view v as select * from t (nolock)", NONE),
            (
                "/* c */ CREATE PROC p AS SELECT * FROM t WITH (NOLOCK)",
                NONE,
            ),
            (
                "CREATE PROCEDURE p AS SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
                NONE,
            ),
            (
                "ALTER FUNCTION f() RETURNS int AS BEGIN RETURN (SELECT 1 FROM t (NOLOCK)) END",
                NONE,
            ),
            (
                "ALTER TRIGGER r ON t AFTER UPDATE AS SELECT 1 FROM u WITH (NOLOCK)",
                NONE,
            ),
            // Other levels and other SETs.
            ("SET TRANSACTION ISOLATION LEVEL READ COMMITTED", NONE),
            ("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", NONE),
            ("SET LOCK_TIMEOUT 0", NONE),
            ("UPDATE #t SET uncommitted = 1", NONE),
            // Unfinished input, which the server refuses.
            ("SELECT * FROM t WITH (NOLOCK", NONE),
            ("SELECT * FROM t (NOLOCK", NONE),
            ("SELECT * FROM", NONE),
            ("", NONE),
            // Dynamic SQL is text the scan doesn't read.
            ("EXEC ('SELECT * FROM t WITH (NOLOCK)')", NONE),
        ] {
            assert_eq!(uncommitted_reads(sql), expected, "{sql}");
        }
    }

    // The limits DESIGN.md §4.3 states, held so that a change to them is a change to the contract.
    #[test]
    fn uncommitted_reads_goes_only_as_far_as_the_text_shows() {
        // The server reads these as a table function given an outer column: the text can't tell.
        assert!(uncommitted_reads("SELECT (SELECT 1 FROM f(nolock)) FROM t").nolock);
        // The table list isn't followed past a derived table or an ON: these are missed.
        assert!(!uncommitted_reads("SELECT * FROM (SELECT 1 AS x) a, b (NOLOCK)").nolock);
        assert!(!uncommitted_reads("SELECT * FROM a JOIN b ON 1 = 1, c (NOLOCK)").nolock);
        // A bare hint after APPLY is missed, for the sake of a function given a column.
        assert!(!uncommitted_reads("SELECT * FROM a CROSS APPLY b (NOLOCK)").nolock);
    }

    // The scan has no budget, so the shapes that make it look ahead must stay linear; a quadratic
    // read of these would take hours.
    #[test]
    fn uncommitted_reads_stays_linear_on_the_shapes_that_look_ahead() {
        for piece in [
            "WITH (NOLOCK ",
            "FROM t (",
            "FROM t (NOLOCK ",
            "SET TRANSACTION ISOLATION LEVEL READ ",
            "(",
            ")",
            ", ",
        ] {
            let sql = piece.repeat(200_000);
            let started = std::time::Instant::now();
            uncommitted_reads(&sql);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "{piece}: {:?}",
                started.elapsed()
            );
        }
    }

    // R48: a SET of an option that adds output lasts for the session, so the run treats every
    // batch from its own on as one whose stop could cancel output.
    #[test]
    fn options_that_add_output_are_found_for_the_batches_after_them() {
        for sql in [
            "SET STATISTICS PROFILE ON",
            "SET STATISTICS XML ON; SELECT 1",
            "set statistics io on",
            "SET STATISTICS IO, TIME ON",
            "SET SHOWPLAN_ALL ON",
            "SET SHOWPLAN_TEXT ON",
            "set showplan_xml on",
            "SET STATISTICS XML OFF",
        ] {
            assert!(sets_output_modes(sql), "{sql}");
        }
        for sql in [
            "SELECT * FROM t",
            "SET NOCOUNT ON",
            "SELECT 'SET STATISTICS XML ON' AS s -- SET STATISTICS IO ON",
            "/* SET SHOWPLAN_XML ON */ SELECT 1",
            "DBCC SHOW_STATISTICS ('dbo.t', 'ix_t')",
            "SELECT * FROM sys.stats",
            "",
        ] {
            assert!(!sets_output_modes(sql), "{sql}");
        }
    }

    // plan-history.md 2.15: input that says XACT_ABORT gets exact counting.
    #[test]
    fn xact_abort_is_found_among_the_tokens() {
        for sql in [
            "SET XACT_ABORT ON",
            "select 1\nset xact_abort on\nselect 2",
            "SET NOCOUNT ON; SET /* x */ Xact_Abort OFF;",
            "CREATE PROC p AS SET XACT_ABORT ON",
        ] {
            assert!(mentions_xact_abort(sql), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "SELECT 'XACT_ABORT' AS [XACT_ABORT] -- XACT_ABORT",
            "/* SET XACT_ABORT ON */ SELECT 1",
            "SELECT XACT_ABORT_2 FROM t",
            "",
        ] {
            assert!(!mentions_xact_abort(sql), "{sql}");
        }
    }

    // F04: --check must not be switchable back to execution by its own input.
    #[test]
    fn compile_only_refuses_noexec() {
        let check_writes = Policy {
            writes: true,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        let check_read_only = Policy {
            writes: false,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        for policy in [check_writes, check_read_only] {
            for sql in [
                "SET NOEXEC OFF",
                "SET NOEXEC ON",
                "select 1\nset noexec off\nselect 2",
            ] {
                let b = check(sql, policy).expect_err(sql);
                assert!(b.reason.contains("--check"), "{}", b.reason);
                // R04: --allow-write can't lift this refusal, so the advice mustn't suggest it.
                assert!(b.advice.starts_with("Remove SET NOEXEC"), "{}", b.advice);
                assert!(!b.advice.contains("Rerun"), "{}", b.advice);
            }
            assert_eq!(
                check("SELECT 'NOEXEC' AS [NOEXEC] -- NOEXEC", policy),
                Ok(())
            );
        }
        assert_eq!(check("INSERT dbo.T VALUES (1)", check_writes), Ok(()));
        assert!(check("INSERT dbo.T VALUES (1)", check_read_only).is_err());
        let open = Policy {
            writes: true,
            compile_only: false,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        assert_eq!(check("SET NOEXEC OFF; DROP TABLE dbo.T", open), Ok(()));
    }

    // F05: malformed input must never panic.
    #[test]
    fn unterminated_quotes_do_not_panic() {
        for sql in [
            "SELECT [é",
            "SELECT \"é",
            "SELECT 'é",
            "SELECT N'é",
            "[é",
            "\"",
            "[",
            "[]]",
            "SELECT [a]]é",
        ] {
            let _ = check(sql, READ_ONLY);
            let _ = check(
                sql,
                Policy {
                    writes: true,
                    compile_only: true,
                    reused_session: false,
                    lock_timeout: 10,
                    snapshot: false,
                },
            );
        }
        // An unterminated string hides everything after it; the server then reports the
        // syntax error, and nothing in the batch runs.
        allowed("SELECT 'unterminated; DELETE FROM t");
    }

    #[test]
    fn arbitrary_input_never_panics() {
        const PIECES: &[&str] = &[
            "[",
            "]",
            "]]",
            "'",
            "''",
            "\"",
            "N'",
            "/*",
            "*/",
            "--",
            "\n",
            "\r\n",
            " ",
            "é",
            "😀",
            "SELECT",
            "EXEC",
            "sp_spaceused",
            ",",
            "(",
            ")",
            ";",
            ".",
            "..",
            "#",
            "##",
            "@",
            "@x",
            "=",
            "NEXT",
            "VALUE",
            "FOR",
            "NOEXEC",
            "INSERT",
            "ALTER",
            "CREATE",
            "DBCC",
            "INTO",
            "TOP",
            "GO",
            "x",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = (next() % 12) as usize;
            let sql: String = (0..len)
                .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                .collect();
            let _ = check(&sql, READ_ONLY);
            let _ = check(
                &sql,
                Policy {
                    writes: true,
                    compile_only: true,
                    reused_session: false,
                    lock_timeout: 10,
                    snapshot: false,
                },
            );
        }
    }

    // What `script::split` goes by, against what the guard reads, on every kind of token glued to
    // every other. A string, a quoted name and a comment are `split`'s own to read.
    #[test]
    fn plain_tokens_end_where_the_lexer_ends_them() {
        const PIECES: &[&str] = &[
            "1",
            "1e",
            "1e-",
            "1e+5",
            "1.",
            "1.5e",
            ".5e",
            "0x",
            "0xFF",
            "0xFF\\\nA",
            "0xFF\\\r\n",
            "0xFF\\\r",
            "0xDELETE",
            "1EXEC",
            "$",
            "$ ",
            "$   ",
            "$-",
            "$+1",
            "$ -1.5",
            "$action",
            "$1e",
            "\\",
            "\\ ",
            "\\-1",
            "\u{A3}",
            "\u{A3} ",
            "\u{A3}-",
            "\u{20AC}1",
            "\u{FF04}",
            "a",
            "a1e",
            "_a",
            "a$",
            "@",
            "@a",
            "@@a",
            "#",
            "#a",
            "##a",
            "\u{E9}",
            "\u{E9}1e",
            "\u{65F6}",
            "\u{1F600}",
            "\u{A0}",
            "\u{3000}",
            "\u{200B}",
            "\u{200D}",
            "\u{FF70}",
            "-",
            "--",
            "---",
            "+",
            " ",
            "\t",
            "\r",
            "\n",
            ",",
            "(",
            ")",
            ".",
            ";",
            "=",
            "*",
            "/",
            "/*c*/",
            "'s'",
            "N's'",
            "[q]",
            "\"q\"",
            "N",
            "n",
        ];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut lines: Vec<String> = PIECES.iter().map(|&p| p.to_string()).collect();
        for &a in PIECES {
            for &b in PIECES {
                lines.push(format!("{a}{b}"));
            }
        }
        for _ in 0..20_000 {
            let len = (next() % 8) as usize;
            lines.push(
                (0..len)
                    .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                    .collect(),
            );
        }
        for line in &lines {
            let base = line.as_ptr() as usize;
            let mut seen = 0;
            for t in Lexer::new(line) {
                let start = t.text.as_ptr() as usize - base;
                let end = start + t.text.len();
                match t.kind {
                    Kind::Word | Kind::Var | Kind::Temp | Kind::Num => {
                        assert_eq!(
                            plain_token_end(line, start),
                            Some(end),
                            "{line:?} at {start}"
                        );
                    }
                    Kind::Punct(_) => {
                        assert_eq!(plain_token_end(line, start), None, "{line:?} at {start}");
                    }
                    Kind::Str | Kind::Quoted => {}
                }
                // A space beyond ASCII is a token of no kind, one character long.
                for (at, c) in line[seen..start].char_indices() {
                    if is_space(c) && !c.is_ascii() {
                        let at = seen + at;
                        assert_eq!(
                            plain_token_end(line, at),
                            Some(at + c.len_utf8()),
                            "{line:?}"
                        );
                    }
                }
                seen = end;
            }
        }
    }

    // plan-history.md 2.14: the guard reads the tokens as a stream and keeps none of them. The
    // tests below pin the stream itself, the case-insensitive matching that replaced the uppercased
    // copy of every token, and inputs with millions of tokens.
    type Seen<'a> = (Kind, &'a str, &'a str, u32);

    fn lex(sql: &str) -> Vec<Seen<'_>> {
        Lexer::new(sql)
            .map(|t| (t.kind, t.text, t.name, t.line))
            .collect()
    }

    #[test]
    fn the_lexer_reads_each_kind_of_token() {
        use Kind::*;
        assert_eq!(
            lex("SELECT [a b], \"c\"\"d\", N'it''s', @v, @@r, #t, ##g, 1.5e3, x.y;"),
            vec![
                (Word, "SELECT", "SELECT", 1),
                (Quoted, "[a b]", "a b", 1),
                (Punct(','), ",", "", 1),
                (Quoted, "\"c\"\"d\"", "c\"\"d", 1),
                (Punct(','), ",", "", 1),
                (Str, "N'it''s'", "", 1),
                (Punct(','), ",", "", 1),
                (Var, "@v", "@v", 1),
                (Punct(','), ",", "", 1),
                (Var, "@@r", "@@r", 1),
                (Punct(','), ",", "", 1),
                (Temp, "#t", "#t", 1),
                (Punct(','), ",", "", 1),
                (Temp, "##g", "##g", 1),
                (Punct(','), ",", "", 1),
                (Num, "1.5e3", "", 1),
                (Punct(','), ",", "", 1),
                (Word, "x", "x", 1),
                (Punct('.'), ".", "", 1),
                (Word, "y", "y", 1),
                (Punct(';'), ";", "", 1),
            ]
        );
        // A word goes on through what the servers don't take as a space or a currency sign, and the
        // name keeps the case written.
        assert_eq!(
            lex("naïve é😀x"),
            vec![(Word, "naïve", "naïve", 1), (Word, "é😀x", "é😀x", 1),]
        );
        assert_eq!(lex(""), vec![]);
        assert_eq!(lex(" \r\n\t -- only a comment\n/* and another */ "), vec![]);
    }

    #[test]
    fn tokens_carry_the_line_they_start_on() {
        use Kind::*;
        // Comments (nested ones too), strings and quoted names span lines; a token's line is
        // the one it starts on, and the lines it spans count for the tokens after it.
        assert_eq!(
            lex("a -- c\n/* x\n/* nested */\n*/ b 'q\nr' [s\nt] c"),
            vec![
                (Word, "a", "a", 1),
                (Word, "b", "b", 4),
                (Str, "'q\nr'", "", 4),
                (Quoted, "[s\nt]", "s\nt", 5),
                (Word, "c", "c", 6),
            ]
        );
        assert_eq!(
            lex("x\r\ny\n\nz"),
            vec![
                (Word, "x", "x", 1),
                (Word, "y", "y", 2),
                (Word, "z", "z", 4),
            ]
        );
    }

    #[test]
    fn the_lexer_ends_malformed_input_at_its_end() {
        use Kind::*;
        // An unterminated string or name runs to the end; a quoted name then has no closing
        // delimiter to strip, and a doubled closing delimiter at the end is still an escape.
        assert_eq!(
            lex("SELECT [é"),
            vec![(Word, "SELECT", "SELECT", 1), (Quoted, "[é", "é", 1)]
        );
        assert_eq!(lex("[a]]"), vec![(Quoted, "[a]]", "a]]", 1)]);
        assert_eq!(lex("\"x"), vec![(Quoted, "\"x", "x", 1)]);
        assert_eq!(lex("'abc\ndef"), vec![(Str, "'abc\ndef", "", 1)]);
        assert_eq!(lex("[]"), vec![(Quoted, "[]", "", 1)]);
        assert_eq!(lex("a /* never closed\nb"), vec![(Word, "a", "a", 1)]);
        assert_eq!(lex("N'"), vec![(Str, "N'", "", 1)]);
    }

    #[test]
    fn a_lexer_is_a_position_that_can_be_copied() {
        fn text(token: Option<Token<'_>>) -> Option<&str> {
            token.map(|t| t.text)
        }
        let lex = Lexer::new("a b\nc");
        assert_eq!(text(lex.ahead(0)), Some("a"));
        assert_eq!(text(lex.ahead(2)), Some("c"));
        assert_eq!(text(lex.ahead(3)), None);
        assert_eq!(lex.ahead(2).map(|t| t.line), Some(2));
        assert_eq!(text(lex.after(1).ahead(0)), Some("b"));
        assert_eq!(text(lex.after(2).ahead(0)), Some("c"));
        assert_eq!(text(lex.after(3).ahead(0)), None);
        assert_eq!(text(lex.after(1_000).ahead(0)), None);
        assert_eq!(lex.after(0).ahead(0).map(|t| t.line), Some(1));
        // Looking ahead moved nothing.
        assert_eq!(text(lex.ahead(0)), Some("a"));
        assert!(lex.word_is(0, "A") && !lex.word_is(1, "A") && lex.word(1) == Some("b"));
        assert_eq!(lex.kind(0), Some(Kind::Word));
        assert_eq!(Lexer::new("(").kind(0), Some(Kind::Punct('(')));
        assert_eq!(Lexer::new("'a'").word(0), None);
    }

    #[test]
    fn keywords_are_upper_cased_into_a_small_buffer() {
        let mut buf = [0; KEYWORD_MAX];
        assert_eq!(keyword("insert", &mut buf), "INSERT");
        assert_eq!(keyword("InSeRt", &mut buf), "INSERT");
        // No keyword has a letter beyond ASCII, so a word with one is no keyword.
        assert_eq!(keyword("é_x", &mut buf), "");
        assert_eq!(keyword("", &mut buf), "");
        let longest = "a".repeat(KEYWORD_MAX);
        assert_eq!(keyword(&longest, &mut buf), longest.to_ascii_uppercase());
        // One byte more than a keyword can have: no arm of the classifier takes "".
        assert_eq!(keyword(&"a".repeat(KEYWORD_MAX + 1), &mut buf), "");
        for list in [BLOCKED, PROCS, MSDB_PROCS, DBCC_READ, STATEMENT_START] {
            for entry in list {
                assert_eq!(*entry, entry.to_ascii_uppercase(), "lists are upper case");
            }
        }
        for entry in MSDB_PROCS {
            assert!(!PROCS.contains(entry), "{entry} is in both lists");
        }
        // An argument check applies only to a procedure the allowlist admits.
        for arg in ARG_CHECKS {
            assert!(PROCS.contains(&arg.name), "{} isn't in PROCS", arg.name);
            let (ArgRule::Without { param, .. } | ArgRule::Only { param, .. }) = arg.rule;
            assert_eq!(param, param.to_ascii_uppercase(), "{param}");
            if let ArgRule::Without { unless, .. } = arg.rule {
                for value in unless {
                    assert_eq!(*value, value.to_ascii_uppercase(), "{value}");
                }
            }
            if let ArgRule::Only {
                value: Literal::Str(value),
                ..
            } = arg.rule
            {
                assert_eq!(value, value.to_ascii_uppercase(), "{value}");
            }
        }
        for entry in BLOCKED {
            assert!(
                entry.len() <= KEYWORD_MAX,
                "{entry} doesn't fit KEYWORD_MAX"
            );
        }
    }

    // Decision 55. Every spelling here that calls the function reached it on SQL Server 2025 (error
    // 15151, for a model that doesn't exist), and every one below the refusals didn't, by a sweep of
    // the BMP through each place in the word (live
    // `the_servers_read_ai_generate_embeddings_as_the_guard_does` holds them).
    #[test]
    fn ai_generate_embeddings_is_refused_by_its_bare_word() {
        const CALL: &str = "(N'x' USE MODEL m)";
        let refusal = |spelled: &str| {
            format!(
                "AI_GENERATE_EMBEDDINGS is not allowed in read-only mode: it can send its text to \
                 an outside endpoint (if it is a column name, write it as [{spelled}])"
            )
        };
        let writes = Policy {
            writes: true,
            ..READ_ONLY
        };
        for spelled in [
            "AI_GENERATE_EMBEDDINGS",
            "ai_generate_embeddings",
            "Ai_GeNeRaTe_EmBeDdInGs",
        ] {
            for sql in [
                format!("SELECT {spelled}{CALL}"),
                format!("SELECT {spelled} {CALL}"),
                format!("SELECT {spelled} /*c*/ {CALL}"),
                format!("SELECT {spelled} --c\n{CALL}"),
                format!("SELECT {spelled}\r\n\t{CALL}"),
                format!("SELECT {spelled}\u{A0}{CALL}"),
                format!("SELECT {spelled}\u{3000}{CALL}"),
                format!("SELECT {spelled}\u{0}{CALL}"),
                format!("SELECT -{spelled}{CALL}"),
                format!("SELECT ~{spelled}{CALL}"),
                format!("SELECT\u{A0}{spelled}{CALL}"),
                format!("SELECT {spelled}(N'x', m)"),
                format!("SELECT {spelled}(N'x' USE MODEL [m])"),
                format!("SELECT {spelled}(N'x' USE MODEL dbo.m)"),
                format!("SELECT {spelled}(N'x' USE MODEL m PARAMETERS '{{}}')"),
                format!("SELECT {spelled}(c USE MODEL m) FROM (SELECT N'x' AS c) AS t"),
                format!("IF {spelled}{CALL} IS NULL SELECT 1"),
                format!("IF 1=0 SELECT {spelled}{CALL}"),
                format!("DECLARE @v vector(3) = {spelled}{CALL}"),
                format!("SELECT 1 AS a WHERE {spelled}{CALL} IS NULL"),
                format!("USE sqlh_test; SELECT {spelled}{CALL}"),
                format!("SELECT ISNULL({spelled}{CALL}, NULL)"),
                format!("SELECT v FROM (SELECT {spelled}{CALL} AS v) AS t"),
                format!("WITH c AS (SELECT {spelled}{CALL} AS v) SELECT v FROM c"),
                format!("INSERT TOP ({spelled}{CALL}) #t SELECT 1"),
                // No call in these: it costs a column of that name its bare spelling, as the other
                // unreserved words of the list do.
                format!("SELECT {spelled} FROM t"),
                format!("SELECT t.{spelled} FROM t"),
                format!("SELECT 1 AS {spelled}"),
                format!("SELECT * FROM {spelled}"),
            ] {
                let b = blocked(&sql);
                assert_eq!(b.reason, refusal(spelled), "{sql:?}");
                assert_eq!(
                    b.advice, "Rerun with --allow-write to run it as written",
                    "{sql:?}"
                );
                assert!(b.lifted_by_write, "{sql:?}");
                assert!(check(&sql, writes).is_ok(), "{sql:?}");
            }
        }
        assert_eq!(
            blocked("SELECT 1 AS a\n\n  , AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)").line,
            3
        );
        assert!(
            blocked("DELETE dbo.t; SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)")
                .reason
                .starts_with("DELETE dbo.t")
        );
        // At a batch's start it isn't told from a procedure call, which is refused all the same.
        assert!(
            blocked("AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)")
                .reason
                .contains(" starts the batch, ")
        );
        let under_check = Policy {
            compile_only: true,
            ..READ_ONLY
        };
        let b = check("SELECT AI_GENERATE_EMBEDDINGS(N'x', m)", under_check).unwrap_err();
        assert_eq!(
            b.advice,
            "Rerun with --allow-write to compile it as written"
        );
        assert_eq!(b.advice_for(Some(&WritesOff::Mcp)), "sqlh mcp is read-only");
        assert_eq!(
            b.advice_for(Some(&WritesOff::Profile("p".into()))),
            "Profile p doesn't allow writes (write_policy = \"deny\")"
        );

        for sql in [
            // A quoted name is a column, or before a parenthesis the servers' syntax error.
            "SELECT [AI_GENERATE_EMBEDDINGS] FROM t",
            "SELECT t.[AI_GENERATE_EMBEDDINGS] FROM t",
            "SELECT \"AI_GENERATE_EMBEDDINGS\" FROM t",
            "SELECT 1 AS [AI_GENERATE_EMBEDDINGS]",
            // With `USE MODEL` these are decision 57's.
            "SELECT [AI_GENERATE_EMBEDDINGS](N'x', m)",
            "SELECT \"AI_GENERATE_EMBEDDINGS\"(N'x', m)",
            "SELECT [sys].[AI_GENERATE_EMBEDDINGS](N'x', m)",
            // Text, not a call.
            "SELECT 'AI_GENERATE_EMBEDDINGS(N''x'' USE MODEL m)' AS a",
            "SELECT N'AI_GENERATE_EMBEDDINGS' AS a",
            "SELECT 1 AS a -- AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)",
            "SELECT 1 AS a /* AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m) */",
            // Compiled, never run.
            "SELECT * FROM sys.dm_exec_describe_first_result_set(N'SELECT \
             AI_GENERATE_EMBEDDINGS(N''x'' USE MODEL m)', NULL, 0)",
            // Another name.
            "SELECT AI_GENERATE_EMBEDDINGSX FROM t",
            "SELECT XAI_GENERATE_EMBEDDINGS FROM t",
            "SELECT AI_GENERATE_EMBEDDING FROM t",
            "SELECT AI_GENERATE_EMBEDDINGS_2 FROM t",
            "SELECT AI_GENERATE_EMBEDDINGSX(N'x', m)",
            "SELECT * FROM AI_GENERATE_CHUNKS(source = N'x', chunk_type = FIXED, chunk_size = 5)",
            "SELECT VECTOR_DISTANCE('cosine', a, b) FROM t",
            "SELECT @AI_GENERATE_EMBEDDINGS AS a",
            "SELECT a FROM #AI_GENERATE_EMBEDDINGS",
            // The servers don't read this word by a collation (error 195): what the comparison
            // skips or reads as a letter makes another name here (the comma form: with `USE MODEL`
            // each is decision 57's too).
            "SELECT AI_GENERATE_EMBEDDINGS\u{218}(N'x', m)",
            "SELECT AI_GENERATE\u{218}_EMBEDDINGS(N'x', m)",
            "SELECT AI_GENE\u{200D}RATE_EMBEDDINGS(N'x', m)",
            "SELECT AI_GENERATE_EMBED\u{FEFF}DINGS(N'x', m)",
            "SELECT \u{218}AI_GENERATE_EMBEDDINGS(N'x', m)",
            "SELECT A\u{26A}_GENERATE_EMBEDDINGS(N'x', m)",
            "SELECT AI_\u{262}ENERATE_EMBEDDINGS(N'x', m)",
            "SELECT AI_GE\u{274}ERATE_EMBEDDINGS(N'x', m)",
            "SELECT AI_GENE\u{280}ATE_EMBEDDINGS(N'x', m)",
            "SELECT AI_GENERATE_EM\u{299}EDDINGS(N'x', m)",
            "SELECT AI_GENERATE_EMBED\u{3031}INGS(N'x', m)",
            "SELECT AI_GENERATE_EMBED\u{30FC}INGS(N'x', m)",
            "SELECT \u{FF21}I_GENERATE_EMBEDDINGS(N'x', m)",
            "SELECT AI_GENERATE\u{301}_EMBEDDINGS(N'x', m)",
            "SELECT AI_G\u{C9}NERATE_EMBEDDINGS(N'x', m)",
        ] {
            allowed(sql);
        }
    }

    /// Alternating case: neither all upper nor all lower.
    fn alternating(word: &str) -> String {
        word.chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_lowercase()
                } else {
                    c.to_ascii_uppercase()
                }
            })
            .collect()
    }

    #[test]
    fn a_call_of_the_function_that_reads_a_url_is_refused_by_any_name_of_it() {
        const REASON: &str = "sys.fn_ledger_retrieve_digests_from_url is not allowed in read-only \
                              mode: it reads from a URL the query names, which can carry text off \
                              the server";
        const ARG: &str = "(N'https://example.invalid/x')";
        let writes = Policy {
            writes: true,
            ..READ_ONLY
        };
        for name in [
            "sys.fn_ledger_retrieve_digests_from_url",
            "fn_ledger_retrieve_digests_from_url",
            "SYS.FN_LEDGER_RETRIEVE_DIGESTS_FROM_URL",
            "master.sys.fn_ledger_retrieve_digests_from_url",
            "master..fn_ledger_retrieve_digests_from_url",
            "[sqlh_test].[sys].[fn_ledger_retrieve_digests_from_url]",
            "\"sys\".\"fn_ledger_retrieve_digests_from_url\"",
            "[fn_ledger_retrieve_digests_from_url ]",
            "::fn_ledger_retrieve_digests_from_url",
            // By `names`: a byte beyond ASCII for any of its letters, as the collation may resolve it.
            "sys.fn_ledger_retr\u{EE}eve_digests_from_url",
            "sys.fn_ledger\u{200D}_retrieve_digests_from_url",
            "sys.fn_ledger_retr\u{26A}eve_digests_from_url",
            "sys.fn_ledger_retrieve_dige\u{FB06}s_from_url",
            "sys.\u{FF46}n_ledger_retrieve_digests_from_url",
            // Full-width, the whole name, which resolves.
            "sys.\u{FF46}\u{FF4E}\u{FF3F}\u{FF4C}\u{FF45}\u{FF44}\u{FF47}\u{FF45}\u{FF52}\u{FF3F}\
             \u{FF52}\u{FF45}\u{FF54}\u{FF52}\u{FF49}\u{FF45}\u{FF56}\u{FF45}\u{FF3F}\u{FF44}\
             \u{FF49}\u{FF47}\u{FF45}\u{FF53}\u{FF54}\u{FF53}\u{FF3F}\u{FF46}\u{FF52}\u{FF4F}\
             \u{FF4D}\u{FF3F}\u{FF55}\u{FF52}\u{FF4C}",
            // Half its letters known, the rest beyond ASCII.
            "sys.fn_ledger_retrieve\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\
             \u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}",
            // A function of the user's of that name loses its call too.
            "dbo.fn_ledger_retrieve_digests_from_url",
        ] {
            for sql in [
                format!("SELECT * FROM {name}{ARG}"),
                format!("SELECT * FROM {name} /*c*/ --c\n{ARG}"),
                format!("SELECT * FROM {name}(@p)"),
                format!("SELECT * FROM sys.objects CROSS APPLY {name}(name) AS u"),
                format!("SELECT (SELECT COUNT(*) FROM {name}{ARG}) AS n"),
                format!("WITH c AS (SELECT * FROM {name}{ARG}) SELECT * FROM c"),
                format!("IF EXISTS (SELECT * FROM {name}{ARG}) SELECT 1"),
                format!("INSERT TOP ((SELECT COUNT(*) FROM {name}{ARG})) #t SELECT 1"),
            ] {
                let b = blocked(&sql);
                assert_eq!(b.reason, REASON, "{sql:?}");
                assert_eq!(
                    b.advice, "Rerun with --allow-write to run it as written",
                    "{sql:?}"
                );
                assert!(b.lifted_by_write, "{sql:?}");
                assert!(check(&sql, writes).is_ok(), "{sql:?}");
            }
        }
        assert_eq!(
            blocked("SELECT 1 AS a\n\nFROM sys.fn_ledger_retrieve_digests_from_url\n(@p)").line,
            3
        );
        // The earlier refusal is the one given.
        assert!(
            blocked("DELETE dbo.t; SELECT * FROM fn_ledger_retrieve_digests_from_url(@p)")
                .reason
                .starts_with("DELETE dbo.t")
        );
        let under_check = Policy {
            compile_only: true,
            ..READ_ONLY
        };
        let b = check(
            "SELECT * FROM sys.fn_ledger_retrieve_digests_from_url(@p)",
            under_check,
        )
        .unwrap_err();
        assert_eq!(
            b.advice,
            "Rerun with --allow-write to compile it as written"
        );
        assert_eq!(b.advice_for(Some(&WritesOff::Mcp)), "sqlh mcp is read-only");

        for sql in [
            // No call: a column, an alias, a table.
            "SELECT fn_ledger_retrieve_digests_from_url FROM t",
            "SELECT t.[fn_ledger_retrieve_digests_from_url], 1 AS fn_ledger_retrieve_digests_from_url FROM t",
            "SELECT * FROM dbo.fn_ledger_retrieve_digests_from_url",
            "SELECT * FROM dbo.fn_ledger_retrieve_digests_from_url AS f WHERE f.a IN (1)",
            // Text.
            "SELECT 'sys.fn_ledger_retrieve_digests_from_url(N''x'')' AS a",
            "SELECT 1 -- sys.fn_ledger_retrieve_digests_from_url(@p)",
            "SELECT 1 /* sys.fn_ledger_retrieve_digests_from_url(@p) */",
            // Other names.
            "SELECT * FROM sys.fn_ledger_retrieve_digests_from_urls(@p)",
            "SELECT * FROM sys.fn_ledger_retrieve_digests(@p)",
            "SELECT * FROM sys.fn_ledger_retrieve_digests_from_url_x(@p)",
            "SELECT * FROM sys.xfn_ledger_retrieve_digests_from_url(@p)",
            "SELECT * FROM sys.fn_trace_gettable(N'C:\\t.trc', DEFAULT)",
            // Names mostly beyond ASCII, which `names` alone takes for any object.
            "SELECT * FROM \u{8868}.\u{95A2}\u{6570}(1)",
            "SELECT \u{E9}.\u{E9}(1), [\u{E9}                  ](1)",
            "SELECT * FROM sys.\u{E9}_from_url(@p)",
            "SELECT * FROM sys.fn_ledger_retr\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\
             \u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}\u{E9}(@p)",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn use_model_inside_a_call_is_refused() {
        const REASON: &str = "USE MODEL is not allowed in read-only mode: it names an external \
                              model, which can send text to an outside endpoint";
        let writes = Policy {
            writes: true,
            ..READ_ONLY
        };
        for sql in [
            "SELECT VECTOR_DISTANCE(N'x' USE MODEL m) AS d",
            "SELECT VECTOR_DISTANCE(N'x' use model m) AS d",
            "SELECT VECTOR_DISTANCE(N'x' USE /*c*/ MODEL m) AS d",
            "SELECT VECTOR_DISTANCE(N'x' USE\r\nMODEL m) AS d",
            "SELECT VECTOR_DISTANCE(N'x' USE MO\u{200D}DEL m) AS d",
            "SELECT ISNULL(VECTOR_DISTANCE(N'x' USE MODEL m), 0) AS d",
            "SELECT * FROM t WHERE f(c USE MODEL m) > 0",
            "INSERT TOP ((SELECT COUNT(*) FROM t WHERE f(c USE MODEL m) > 0)) #t SELECT 1",
        ] {
            let b = blocked(sql);
            assert_eq!(b.reason, REASON, "{sql:?}");
            assert_eq!(
                b.advice, "Rerun with --allow-write to run it as written",
                "{sql:?}"
            );
            assert!(check(sql, writes).is_ok(), "{sql:?}");
        }
        // Decision 55's refusal comes first in its own call.
        assert!(
            blocked("SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)")
                .reason
                .starts_with("AI_GENERATE_EMBEDDINGS")
        );
        for sql in [
            // The statement, and the database of that name.
            "USE model",
            "USE model; SELECT 1",
            "SELECT 1; USE MODEL",
            "IF 1 = 1 USE model",
            "SELECT name FROM model.sys.objects",
            // Other words after USE in parentheses, and MODEL quoted, the servers' error 102.
            "SELECT * FROM t OPTION (USE HINT ('FORCE_LEGACY_CARDINALITY_ESTIMATION'))",
            "SELECT * FROM t OPTION (USE PLAN N'<x/>')",
            "SELECT f(c USE [MODEL] m)",
            "SELECT 'f(c USE MODEL m)' AS a -- f(c USE MODEL m)",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn every_list_matches_in_any_case() {
        for word in BLOCKED {
            for spelled in [word.to_ascii_lowercase(), alternating(word)] {
                let b = blocked(&format!("SELECT {spelled} FROM t"));
                assert_eq!(
                    b.reason,
                    format!(
                        "{word} is not allowed in read-only mode (if it is a column name, write it as [{spelled}])"
                    )
                );
            }
        }
        // A procedure only in its lowercase spelling, with `master`, `sys` and `dbo` (decision 62,
        // amended by R54); the keyword in any case.
        for proc in PROCS {
            let lower = proc.to_ascii_lowercase();
            // A procedure that runs only with an argument gets the one it takes.
            let args = ARG_CHECKS
                .iter()
                .find(|arg| arg.name == *proc)
                .and_then(|arg| match arg.rule {
                    ArgRule::Only {
                        value: Literal::Str(value),
                        optional: false,
                        ..
                    } => Some(format!(" '{value}'")),
                    _ => None,
                })
                .unwrap_or_default();
            allowed(&format!("EXEC {lower}{args}"));
            allowed(&format!("exec sys.{lower}{args}"));
            allowed(&format!("EXEC [master].[dbo].[{lower}]{args}"));
            allowed(&format!("EXEC master.sys.{lower}{args}"));
            allowed(&format!("EXEC master..{lower}{args}"));
            // An implicit call is the same word as the batch's first.
            allowed(&format!("{lower}{args}"));
            let other = alternating(proc);
            for (sql, shown) in [
                (format!("EXEC {other}"), other.clone()),
                (format!("exec Sys.{lower}"), format!("Sys.{lower}")),
                (
                    format!("EXEC MASTER.dbo.{lower}"),
                    format!("MASTER.dbo.{lower}"),
                ),
                (
                    format!("EXEC [MASTER].[dbo].[{lower}]"),
                    format!("[MASTER].[dbo].[{lower}]"),
                ),
                (
                    format!("EXEC Master.sys.{lower}"),
                    format!("Master.sys.{lower}"),
                ),
                (format!("EXEC mAsTeR..{lower}"), format!("mAsTeR..{lower}")),
                (
                    format!("EXEC [master].[DBO].[{lower}]"),
                    format!("[master].[DBO].[{lower}]"),
                ),
                (
                    format!("EXEC master.SYS.{other}"),
                    format!("master.SYS.{other}"),
                ),
                (other.clone(), other.clone()),
            ] {
                let b = blocked(&sql);
                assert!(
                    b.reason.ends_with(&format!(
                        "{shown}: only the lowercase spelling is taken as the system procedure (in \
                         a case-sensitive database another case can name a different one)"
                    )),
                    "{sql}: {}",
                    b.reason
                );
                assert_eq!(
                    b.advice,
                    format!(
                        "Write it as {lower}, or rerun with --allow-write to run it as written"
                    ),
                    "{sql}"
                );
            }
        }
        for command in DBCC_READ {
            // A command whose arguments decide gets the form that only reads.
            let args = match *command {
                "CHECKCONSTRAINTS" => " (N'dbo.t')",
                "CHECKIDENT" => " (N'dbo.t', NORESEED)",
                "SQLPERF" => " (LOGSPACE)",
                _ => "",
            };
            allowed(&format!("dbcc {}{args}", command.to_ascii_lowercase()));
            allowed(&format!("DbCc {}{args}", alternating(command)));
        }
        assert_eq!(
            blocked("dbcc freeproccache").reason,
            "DBCC FREEPROCCACHE isn't on sqlh's list of read-only DBCC commands"
        );
        // No command to name, or none that is a bare word: refused all the same.
        assert_eq!(
            blocked("dbcc").reason,
            "DBCC ? isn't on sqlh's list of read-only DBCC commands"
        );
        assert_eq!(
            blocked("DBCC [OPENTRAN]").reason,
            "DBCC [OPENTRAN] isn't on sqlh's list of read-only DBCC commands"
        );
        assert_eq!(
            blocked("DBCC 'x'").reason,
            "DBCC ? isn't on sqlh's list of read-only DBCC commands"
        );
        for word in STATEMENT_START {
            for spelled in [word.to_ascii_lowercase(), alternating(word)] {
                // Whatever else the batch does, it isn't taken for a procedure call.
                if let Err(b) = check(&format!("{spelled} x"), READ_ONLY) {
                    assert!(!b.reason.contains("starts the batch"), "{spelled}: {b:?}");
                }
            }
        }
        assert!(blocked("selectx 1").reason.contains("starts the batch"));
        for (sql, what) in [
            ("begin tran", "BEGIN TRAN"),
            ("Begin Transaction", "BEGIN TRANSACTION"),
            ("BEGIN distributed TRAN", "BEGIN DISTRIBUTED"),
            ("begin dialog conversation @h", "BEGIN DIALOG"),
        ] {
            assert_eq!(blocked(sql).reason, format!("{what} would write"), "{sql}");
        }
        assert!(
            check(
                "sET nOeXeC oN",
                Policy {
                    writes: true,
                    compile_only: true,
                    reused_session: false,
                    lock_timeout: 10,
                    snapshot: false,
                }
            )
            .is_err()
        );
        assert!(
            blocked("exec sp_spaceused @UpdateUsage = 1")
                .reason
                .contains("UPDATEUSAGE")
        );
        assert!(
            blocked("select next value for dbo.s")
                .reason
                .contains("dbo.s")
        );
    }

    #[test]
    fn long_words_are_names_not_keywords() {
        let long = "x".repeat(100_000);
        allowed(&format!("SELECT {long} FROM t"));
        allowed(&format!("SELECT [{long}], '{long}' FROM {long}"));
        // Past the keyword buffer, but a name the procedure list has.
        allowed("exec sp_describe_undeclared_parameters N'select 1'");
        assert!(
            blocked("EXEC SP_DESCRIBE_UNDECLARED_PARAMETERS N'select 1'")
                .reason
                .contains("only the lowercase spelling")
        );
        // Words that begin like a keyword, and are longer than one, are not that keyword.
        allowed("SELECT INSERTXXXXXXXXXXXXXXXXX, UPDATEUPDATEUPDATEUPDATE, DROPPED, INTOO FROM t");
        allowed("SELECT OPENDATASOURCES, OPENDATASOURCEXX, SENDER, CREATED FROM t");
        let b = blocked("SELECT OPENDATASOURCE");
        assert!(b.reason.starts_with("OPENDATASOURCE is not allowed"));
        // Long words are refused like short ones, whatever `shown` does to the message
        // (`a_refusal_cuts_a_name_that_cant_be_real`).
        assert!(blocked(&format!("EXEC {long}")).reason.ends_with(
            "isn't on sqlh's list of read-only procedures, so sqlh can't tell what it does"
        ));
        assert!(
            blocked(&format!("{long} 1"))
                .reason
                .contains(" starts the batch, ")
        );
        assert!(
            blocked(&format!("DBCC {long}"))
                .reason
                .ends_with("isn't on sqlh's list of read-only DBCC commands")
        );
        // The name of a DDL statement is sqlh's own, so a long word after it isn't shown.
        assert_eq!(
            blocked(&format!("ALTER {long}")).reason,
            "ALTER would write"
        );
        assert_eq!(
            blocked(&format!("CREATE {long} ON t")).reason,
            "CREATE would write"
        );
    }

    // The refusals' line numbers are the contract of plan-history.md 2.14's restructuring: the line
    // of the keyword that makes the write, through comments and multi-line strings and names.
    #[test]
    fn refusals_name_the_line_of_their_keyword() {
        for (sql, line) in [
            ("-- c\n\nPurgeIt 1", 3),
            ("/* a\nb */ Purge 1", 2),
            ("SELECT 1\n\n  INSERT dbo.T VALUES (1)", 3),
            ("SELECT 1\nINSERT ##g VALUES (1)", 2),
            ("SELECT 'a\nb'\nSELECT NEXT VALUE FOR s", 3),
            ("SELECT 1\n/* x\n*/ SELECT Send", 3),
            ("SELECT 1\nEXEC dbo.sp_who", 2),
            ("SELECT 1;\nEXEC sp_spaceused N'a',\n N'true'", 2),
            ("SELECT 1\nDBCC FREEPROCCACHE", 2),
            ("SELECT 1\nEXEC (\n'x')", 2),
            ("SELECT 1\nDROP TABLE #a,\n dbo.b", 2),
            ("SELECT [a\nb]\nBEGIN\nTRAN", 3),
            ("SELECT 1\nUPDATE TOP (\n5) dbo.T SET x = 1", 2),
            ("SELECT 1\nCREATE\nINDEX ix ON dbo.T (a)", 2),
            ("SELECT 1\nDELETE\nFROM\ndbo.T", 2),
            ("SELECT 1\nEXEC @p", 2),
            ("SELECT 1\nEXECUTE AS USER = 'x' WITH NO REVERT", 2),
        ] {
            assert_eq!(blocked(sql).line, line, "{sql:?}");
        }
        let b = check(
            "SELECT 1\n/* x */\nSET NOEXEC OFF",
            Policy {
                writes: true,
                compile_only: true,
                reused_session: false,
                lock_timeout: 10,
                snapshot: false,
            },
        )
        .expect_err("refused");
        assert_eq!(b.line, 3);
        // An EXEC is reported on its own line (R18): not on line 1 when nothing follows it,
        // and not on the line of its name when that is further down.
        assert_eq!(blocked("SELECT 1\nEXEC").line, 2);
        assert_eq!(blocked("SELECT 1\n\n-- c\nEXECUTE").line, 4);
        assert_eq!(blocked("SELECT 1\nEXEC\n  dbo.sp_who").line, 2);
        assert_eq!(blocked("SELECT 1\nEXEC\n\n  sp_spaceused N'a', 1").line, 2);
        assert_eq!(
            blocked("SELECT 1\n\nEXECUTE\n\nsp_who2 ; EXEC\nsp_spaceused N'a', 1").line,
            5
        );
        assert_eq!(blocked("SELECT 1\nEXEC\n(\n'x')").line, 2);
    }

    // The refusal for a TOP clause that is not closed yet when a later keyword refuses, and the
    // nested clauses among themselves, come out as when each clause's target was looked up at
    // its keyword: the earliest keyword's. (The expected values are what the guard of `3ef8f3c`,
    // which scanned ahead from every keyword, gave for these inputs.)
    #[test]
    fn open_top_clauses_refuse_in_the_order_of_their_keywords() {
        for (sql, line, reason) in [
            (
                "SELECT 1\nUPDATE TOP (\nDELETE FROM dbo.Z) dbo.T SET x = 1",
                2,
                "UPDATE dbo.T would write",
            ),
            (
                "SELECT 1\nUPDATE TOP (\nDELETE FROM dbo.Z) @t SET x = 1",
                3,
                "DELETE dbo.Z would write",
            ),
            (
                "UPDATE TOP (DELETE TOP (INSERT INTO dbo.A) dbo.B) dbo.C SET x = 1",
                1,
                "UPDATE dbo.C would write",
            ),
            (
                "UPDATE TOP (DELETE TOP (INSERT INTO dbo.A) dbo.B) @t SET x = 1",
                1,
                "DELETE dbo.B would write",
            ),
            (
                "UPDATE TOP (DELETE TOP (INSERT INTO #a) dbo.B) @t SET x = 1",
                1,
                "DELETE dbo.B would write",
            ),
            (
                "UPDATE TOP (DELETE TOP (INSERT INTO #a) @b) dbo.C SET x = 1",
                1,
                "UPDATE dbo.C would write",
            ),
            (
                "UPDATE TOP (1) @t SET x = 1;\nDELETE TOP (2) dbo.Q",
                2,
                "DELETE dbo.Q would write",
            ),
            (
                "UPDATE TOP (1) dbo.T SET x = 1;\nDELETE TOP (2) dbo.Q",
                1,
                "UPDATE dbo.T would write",
            ),
            (
                "INSERT TOP (1) INTO #t SELECT 1;\nINSERT TOP (SELECT 1) dbo.Q SELECT 1",
                2,
                "INSERT dbo.Q would write",
            ),
            (
                "DELETE TOP (1) FROM @t; DELETE TOP (1) FROM dbo.U",
                1,
                "DELETE dbo.U would write",
            ),
            (
                "DELETE TOP ((1) + (2)) FROM ##g",
                1,
                "DELETE ##g would write to a global temp table, which other sessions share",
            ),
            // Never closed, or closed once too often: no target.
            ("UPDATE TOP (1", 1, "UPDATE ? would write"),
            ("UPDATE TOP (UPDATE TOP (1) @t", 1, "UPDATE ? would write"),
            ("UPDATE TOP (1) ) @t", 1, "UPDATE ? would write"),
            (
                "UPDATE TOP (UPDATE TOP (1) @t) @t SET x = 1 )))) DELETE dbo.Q",
                1,
                "DELETE dbo.Q would write",
            ),
        ] {
            let b = blocked(sql);
            assert_eq!((b.line, b.reason.as_str()), (line, reason), "{sql:?}");
        }
        allowed("UPDATE TOP (UPDATE TOP (1) @t) @t SET x = 1");
        allowed("INSERT TOP (5) INTO #t SELECT 1");
        allowed("DELETE TOP (SELECT TOP (1) 1) FROM @t");
    }

    /// The work a write-classifier pass over `sql` takes, in the units of `Work`.
    fn work_of(sql: &str) -> u64 {
        let work = Work::new(sql, WORK_BASE, WORK_PER_BYTE);
        let _ = Guard {
            sql,
            work: &work,
            compile_only: false,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        }
        .check_writes();
        work.used.get()
    }

    // R18: the shapes whose lookahead used to read the same suffix from every keyword now take
    // one look at each token, however deep they nest, and an input they can't be read in one
    // look from is refused.
    #[test]
    fn nested_top_clauses_are_read_in_one_pass() {
        // The reviewer's input, at the depths of its measurements.
        for n in [2_000, 4_000, 8_000, 16_000, MAX_OPEN_TOP] {
            let sql = format!("{}@t{}", "UPDATE TOP (".repeat(n), ") @t ".repeat(n));
            allowed(&sql);
            // 12 reads a level; the old scan read n^2 of them.
            assert!(work_of(&sql) < 13 * n as u64, "{n}: {}", work_of(&sql));
            // A refusal at the end of it is found and named with its own line.
            let b = blocked(&format!("{sql}\nDELETE FROM dbo.T"));
            assert_eq!((b.line, b.reason.as_str()), (2, "DELETE dbo.T would write"));
        }
        // One level deeper than the classifier remembers is refused, whatever follows.
        let n = MAX_OPEN_TOP + 1;
        let sql = format!("{}@t{}", "UPDATE TOP (".repeat(n), ") @t ".repeat(n));
        let b = blocked(&sql);
        assert_eq!(b.line, 1);
        assert_eq!(
            b.reason,
            format!(
                "this input is too complex for the read-only check: TOP ( clauses are nested \
                 more than {MAX_OPEN_TOP} deep"
            )
        );
        assert!(b.advice.contains("split it into smaller batches"));
        assert!(b.advice.contains("--allow-write"));
        // The writes the clauses before it make are still checked first.
        let b = blocked(&format!("UPDATE TOP (1) dbo.T SET x = 1\n{sql}"));
        assert_eq!((b.line, b.reason.as_str()), (1, "UPDATE dbo.T would write"));
        // Deep parentheses inside one clause are not clauses.
        allowed(&format!(
            "UPDATE TOP ({}1{}) #t SET x = 1",
            "(".repeat(50_000),
            ")".repeat(50_000)
        ));
        // A clause that is never closed reads to the end once, however many follow.
        let b = blocked(&"DELETE TOP (".repeat(10_000));
        assert_eq!(b.reason, "DELETE ? would write");
        // --allow-write skips the classifier, so no limit of it applies.
        let writes = Policy {
            writes: true,
            compile_only: false,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        assert_eq!(check(&sql, writes), Ok(()));
    }

    #[test]
    fn sp_spaceused_arguments_are_scanned_a_bounded_number_of_times() {
        // Parentheses in the arguments of a call that takes none: a few are read, many are not.
        allowed("EXEC sp_spaceused (N'a')");
        let half = MAX_ARG_PARENS / 2;
        let (open, close) = ("(".repeat(half), ")".repeat(half));
        allowed(&format!("EXEC sp_spaceused {open}{close}; SELECT 1"));
        let parens = "(".repeat(MAX_ARG_PARENS);
        let b = blocked(&format!("SELECT 1\nEXEC sp_spaceused {parens}("));
        assert_eq!(b.line, 2);
        assert_eq!(
            b.reason,
            format!(
                "this input is too complex for the read-only check: the arguments of \
                 sp_spaceused have more than {MAX_ARG_PARENS} parentheses"
            )
        );
        assert!(b.advice.contains("--allow-write"));
        // What the arguments say before the limit still counts.
        assert!(
            blocked(&format!("EXEC sp_spaceused N'a', 1 {parens}("))
                .reason
                .contains("UPDATEUSAGE")
        );
        // A call after a stray `)` is the shape that kept every scan going: `) (` before each
        // call holds one parenthesis open at all of them. Each scan stops at its ninth.
        for unit in [
            "EXEC sp_spaceused ) (",
            "EXEC sp_spaceused (",
            "EXEC sp_spaceused ( ) (",
        ] {
            let sql = unit.repeat(50_000);
            let b = blocked(&sql);
            assert!(b.reason.contains("too complex"), "{unit}: {}", b.reason);
            assert!(work_of(&sql) < 1_000, "{unit}: {}", work_of(&sql));
        }
        // Calls that do nest a few parentheses are read about as often as they nest.
        for k in 1..=MAX_ARG_PARENS / 2 {
            let unit = format!("{}{}", "EXEC sp_spaceused (".repeat(k), ")".repeat(k));
            let sql = unit.repeat(5_000);
            allowed(&sql);
            assert!(
                work_of(&sql) < 3 * sql.len() as u64 / 2,
                "{k}: {}",
                work_of(&sql)
            );
        }
    }

    // R18: the work budget, the backstop under all of the above. The real one is too large to
    // reach with any input this size, so these use a small one.
    #[test]
    fn input_over_its_work_budget_is_refused() {
        let policy = READ_ONLY;
        let sql = "SELECT 1\n".repeat(1_000);
        // 1,000 lines of 2 tokens: a pass reads about 2,300 units' worth.
        assert_eq!(check_within(&sql, policy, 10_000, 0), Ok(()));
        let b = check_within(&sql, policy, 1_000, 0).expect_err("over the budget");
        assert!(
            b.reason.starts_with(
                "this input is too complex for the read-only check: it would take more than 1000 \
                 token reads"
            ),
            "{}",
            b.reason
        );
        assert!(b.advice.contains("split it into smaller batches with GO"));
        assert!(b.advice.contains("--allow-write"));
        // It names the line it ran out on: about half way.
        assert!((400..=600).contains(&b.line), "{}", b.line);
        // The budget grows with the text.
        assert_eq!(check_within(&sql, policy, 0, 1), Ok(()));
        assert!(check_within(&sql, policy, 0, 0).is_err());
        // A refusal found within the budget stands.
        let sql = format!("DELETE FROM dbo.T\n{}", "SELECT 1\n".repeat(100_000));
        let b = check_within(&sql, policy, 100, 0).expect_err("refused");
        assert_eq!((b.line, b.reason.as_str()), (1, "DELETE dbo.T would write"));
        // Spent before the refusal it would have found: the answer is the budget's, not a
        // verdict on the truncated text.
        let sql = format!("{}\nDELETE FROM dbo.T", "SELECT 1\n".repeat(100_000));
        let b = check_within(&sql, policy, 100, 0).expect_err("refused");
        assert!(b.reason.contains("too complex"), "{}", b.reason);
        // Nothing is read when no check applies.
        let open = Policy {
            writes: true,
            compile_only: false,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        assert_eq!(check_within(&sql, open, 0, 0), Ok(()));
        // --check's NOEXEC search has a budget of its own, and the write classifier another.
        let both = Policy {
            writes: false,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        let sql = "SELECT 1\n".repeat(1_000);
        assert_eq!(check_within(&sql, both, 3_000, 0), Ok(()));
        let b = check_within(&sql, both, 1_000, 0).expect_err("over the budget");
        assert!(b.reason.contains("too complex"), "{}", b.reason);
    }

    #[test]
    fn a_repeated_lookahead_is_charged_each_time() {
        // Charged by what is read, lookahead included: the same text read twice costs twice.
        let work = Work::new("a b c d", 100, 0);
        let lex = Lexer::metered("a b c d", &work);
        assert_eq!(work.used.get(), 0);
        assert!(lex.ahead(2).is_some());
        assert_eq!(work.used.get(), 3);
        assert!(lex.ahead(2).is_some());
        assert_eq!(work.used.get(), 6);
        assert!(lex.after(4).ahead(0).is_none());
        assert_eq!(work.used.get(), 6 + 4 + 1);
        // Big tokens cost one more unit for each 32 bytes they, and what precedes them, take.
        let text = format!("x '{}' /* {} */ y", "s".repeat(100), "c".repeat(100));
        let work = Work::new(&text, 1_000, 0);
        let all: Vec<_> = Lexer::metered(&text, &work).collect();
        assert_eq!(all.len(), 3);
        assert!(
            work.used.get() >= 4 + 100 / 32 + 100 / 32,
            "{}",
            work.used.get()
        );
        assert!(!work.exceeded());
        // Once the limit is passed the lexer, and its copies, report the end of the input,
        // and the line it passed it on is kept.
        let text = "a\nb\nc\nd\ne\nf\n";
        let work = Work::new(text, 3, 0);
        let mut lex = Lexer::metered(text, &work);
        let copy = lex.clone();
        assert_eq!(lex.by_ref().count(), 4);
        assert!(work.exceeded());
        assert_eq!(work.line.get(), 4);
        assert!(copy.ahead(0).is_none());
        // An unmetered lexer is never cut off.
        assert_eq!(Lexer::new(text).count(), 6);
    }

    // A refusal never depends on how much comes after it, and a pass takes one look at each
    // token: inputs with hundreds of thousands of tokens in the shapes that used to be the
    // expensive ones (a name, a TOP clause, a DROP list).
    #[test]
    fn inputs_with_many_tokens_are_checked_in_one_pass() {
        let n = 200_000;
        allowed(&"SELECT 1\n".repeat(n));
        allowed(&"(".repeat(n));
        allowed(&format!("DROP TABLE {}#a", "#a, ".repeat(n)));
        // A list's costliest shape, under its budget of 3 units a byte (DESIGN.md §7's figure): a
        // name's two reads and the comma's, then the main pass's two, on two bytes.
        let list = format!("DROP TABLE {}#", "#,".repeat(n));
        allowed(&list);
        let cost = work_of(&list) as f64 / list.len() as f64;
        assert!(cost < 2.6, "{cost}");
        allowed(&format!(
            "UPDATE TOP ({}1{}) #t SET x = 1",
            "(".repeat(n),
            ")".repeat(n)
        ));
        let b = blocked(&format!("{}\nDELETE FROM dbo.T", "(".repeat(n)));
        assert_eq!(b.line, 2);
        let b = blocked(&format!("{}\nDROP TABLE #a, dbo.T", ",".repeat(n)));
        assert_eq!(b.reason, "DROP TABLE dbo.T would write");
        assert_eq!(b.line, 2);
        // Read to its end, though a refusal shows only as much as a name can have.
        let b = blocked(&format!("EXEC {}a", "a.".repeat(n)));
        assert_eq!(
            b.reason,
            format!(
                "EXEC a.a.a.a…[+{}] isn't on sqlh's list of read-only procedures, so sqlh can't \
                 tell what it does",
                2 * n + 1 - 7
            )
        );
        // A TOP clause that is never closed reads to the end and finds no target.
        let b = blocked(&format!("DELETE TOP ({}", "(".repeat(n)));
        assert_eq!(b.reason, "DELETE ? would write");
        // sp_spaceused's arguments are read up to the end, or to the next statement.
        let args = ", NULL".repeat(n);
        assert!(
            blocked(&format!("EXEC sp_spaceused N'a'{args}"))
                .reason
                .contains("UPDATEUSAGE")
        );
        allowed(&format!("EXEC sp_spaceused N'a'; SELECT 1{args}"));
    }

    fn spaces() -> Vec<char> {
        let beyond_ascii = [
            ('\u{85}', '\u{85}'),
            ('\u{A0}', '\u{A0}'),
            ('\u{1680}', '\u{1680}'),
            ('\u{2000}', '\u{200B}'),
            ('\u{2028}', '\u{2029}'),
            ('\u{202F}', '\u{202F}'),
            ('\u{205F}', '\u{205F}'),
            ('\u{3000}', '\u{3000}'),
        ];
        ('\0'..=' ')
            .chain(beyond_ascii.iter().flat_map(|&(from, to)| from..=to))
            .collect()
    }

    // The sets as `sys.dm_exec_describe_first_result_set` gave them for every code point on SQL
    // Server 2016 SP3 and 2025; the live test `the_servers_read_the_guards_characters_as_it_does`
    // checks the same lists against a real server.
    #[test]
    fn the_guards_spaces_and_currency_signs_are_exactly_the_servers() {
        let spaces = spaces();
        let currency = [
            ('\u{A2}', '\u{A5}'),
            ('\u{9F2}', '\u{9F3}'),
            ('\u{E3F}', '\u{E3F}'),
            ('\u{17DB}', '\u{17DB}'),
            ('\u{20A0}', '\u{20B1}'),
            ('\u{FDFC}', '\u{FDFC}'),
            ('\u{FE69}', '\u{FE69}'),
            ('\u{FF04}', '\u{FF04}'),
            ('\u{FFE0}', '\u{FFE1}'),
            ('\u{FFE5}', '\u{FFE6}'),
        ];
        for c in '\u{80}'..=char::MAX {
            assert_eq!(is_space(c), spaces.contains(&c), "U+{:04X}", c as u32);
            assert_eq!(
                is_currency(c),
                currency.iter().any(|&(from, to)| (from..=to).contains(&c)),
                "U+{:04X}",
                c as u32
            );
        }
    }

    #[test]
    fn tokens_end_where_the_servers_end_them() {
        let cases: &[(&str, &[&str])] = &[
            ("1DELETE t", &["1", "DELETE", "t"]),
            ("1.DELETE", &["1.", "DELETE"]),
            ("1.5DELETE", &["1.5", "DELETE"]),
            ("1.2.3DELETE", &["1.2", ".", "3", "DELETE"]),
            (".5DELETE", &[".", "5", "DELETE"]),
            ("1eDELETE", &["1e", "DELETE"]),
            ("1e5DELETE", &["1e5", "DELETE"]),
            ("1E+5DELETE", &["1E+5", "DELETE"]),
            ("1e-5DELETE", &["1e-5", "DELETE"]),
            ("1.5e5DELETE", &["1.5e5", "DELETE"]),
            ("1e+DELETE", &["1e+", "DELETE"]),
            // An exponent's sign is the number's with no digit after it, so what follows it starts
            // over: `1e--1` has no comment, and `1e---1` and `1e+--1` do.
            ("1e--1 DELETE", &["1e-", "-", "1", "DELETE"]),
            ("1.e--1", &["1.e-", "-", "1"]),
            (".5e--1", &[".", "5e-", "-", "1"]),
            ("1E-/**/2", &["1E-", "2"]),
            ("1e---1 DELETE", &["1e-"]),
            ("1e+--1 DELETE", &["1e+"]),
            ("1e --1 DELETE", &["1e"]),
            ("0x--1 DELETE", &["0x"]),
            ("1,000DELETE", &["1", ",", "000", "DELETE"]),
            ("0xINSERT", &["0x", "INSERT"]),
            ("0XINSERT", &["0X", "INSERT"]),
            ("0xDELETE", &["0xDE", "LETE"]),
            ("0x1FKILL", &["0x1F", "KILL"]),
            // A backslash at a line's end is inside a binary literal, and nothing else's.
            ("0xAA\\\nAWAITFOR", &["0xAA\\\nA", "WAITFOR"]),
            ("0xAA\\\r\nAWAITFOR", &["0xAA\\\r\nA", "WAITFOR"]),
            (
                "0x\\\nAA\\\n\\\nBB\\\nKILL",
                &["0x\\\nAA\\\n\\\nBB\\\n", "KILL"],
            ),
            ("0xAA\\\rAWAITFOR", &["0xAA\\\r", "AWAITFOR"]),
            ("0xAA\\\rBB", &["0xAA\\\r", "BB"]),
            ("0xAA\\\r\rBB", &["0xAA\\\r", "BB"]),
            ("1\\\r2", &["1", "\\", "2"]),
            ("0xAA\\ \nAWAITFOR", &["0xAA", "\\", "AWAITFOR"]),
            ("0xAA\\\n AWAITFOR", &["0xAA\\\n", "AWAITFOR"]),
            ("1\\\n2", &["1", "\\", "2"]),
            ("1N'a'", &["1", "N'a'"]),
            // A money literal takes no exponent: `$1eDELETE` is `$1` with an alias.
            ("$1DELETE", &["$1", "DELETE"]),
            ("$1.5DELETE", &["$1.5", "DELETE"]),
            ("$.5DELETE", &["$.5", "DELETE"]),
            ("$1,000DELETE", &["$1", ",", "000", "DELETE"]),
            ("$-1DELETE", &["$-1", "DELETE"]),
            ("$+.5EXEC", &["$+.5", "EXEC"]),
            ("$ 1EXEC", &["$ 1", "EXEC"]),
            ("$  -1.5EXEC", &["$  -1.5", "EXEC"]),
            ("$ .5EXEC", &["$ .5", "EXEC"]),
            ("$+ 1EXEC", &["$+", "1E", "XEC"]),
            ("$\t1EXEC", &["$", "1E", "XEC"]),
            // A money literal's sign is its own with no number after it, the same way.
            ("$--1 DELETE", &["$-", "-", "1", "DELETE"]),
            ("$ --1 DELETE", &["$ -", "-", "1", "DELETE"]),
            ("$   --1", &["$   -", "-", "1"]),
            ("\\--1 DELETE", &["\\-", "-", "1", "DELETE"]),
            ("£--1 DELETE", &["£-", "-", "1", "DELETE"]),
            ("£ --1 DELETE", &["£ -", "-", "1", "DELETE"]),
            ("$---1 DELETE", &["$-"]),
            ("$+--1 DELETE", &["$+"]),
            ("$ +--1 DELETE", &["$ +"]),
            ("$\t--1 DELETE", &["$"]),
            ("$ /*c*/ --1 DELETE", &["$"]),
            ("$ a", &["$", "a"]),
            ("$ EXEC", &["$", "EXEC"]),
            ("$,1", &["$", ",", "1"]),
            ("1EXEC", &["1E", "XEC"]),
            ("1e5EXEC", &["1e5", "EXEC"]),
            ("$1eDELETE", &["$1", "eDELETE"]),
            ("£1DELETE", &["£1", "DELETE"]),
            ("£.5DELETE", &["£.5", "DELETE"]),
            ("£DELETE", &["£", "DELETE"]),
            ("£1EXEC", &["£1", "EXEC"]),
            ("£ -1EXEC", &["£ -1", "EXEC"]),
            ("£e5", &["£", "e5"]),
            ("€1 ¥2", &["€1", "¥2"]),
            ("a£DELETE", &["a", "£", "DELETE"]),
            ("\\1EXEC", &["\\1", "EXEC"]),
            ("\\ -1EXEC", &["\\ -1", "EXEC"]),
            ("\\DELETE", &["\\", "DELETE"]),
            // Not a number: the pseudocolumns, and a name that goes on.
            ("$action $DELETE", &["$action", "$DELETE"]),
            ("a$1DELETE a1DELETE", &["a$1DELETE", "a1DELETE"]),
            ("@a1DELETE #b1DELETE", &["@a1DELETE", "#b1DELETE"]),
            // Beyond ASCII: a name goes on, and a server's space ends it.
            ("é1è ñ", &["é1è", "ñ"]),
            ("a\u{200D}b", &["a\u{200D}b"]),
            ("a\u{FEFF}b", &["a\u{FEFF}b"]),
            ("a\u{A0}b", &["a", "b"]),
            ("\u{3000}a\u{200B}b\u{85}", &["a", "b"]),
            ("@a\u{A0}#b\u{2003}c", &["@a", "#b", "c"]),
            // A comment ends at LF or at a lone CR, and at nothing else.
            ("a --b\nc", &["a", "c"]),
            ("a --b\rc", &["a", "c"]),
            ("a --b\r\nc", &["a", "c"]),
            ("a --b\u{2028}c\u{85}d", &["a"]),
            ("a /* b\rc */ d", &["a", "d"]),
            ("'a--b\rc'd", &["'a--b\rc'", "d"]),
        ];
        for (sql, expected) in cases {
            let texts: Vec<&str> = lex(sql).iter().map(|seen| seen.1).collect();
            assert_eq!(texts, *expected, "{sql:?}");
        }
    }

    // The servers don't start a new line at a lone CR (`SELECT 1/0` after two of them is their
    // line 1), so a refusal's line doesn't either.
    #[test]
    fn a_lone_cr_ends_a_comment_but_starts_no_line() {
        assert_eq!(blocked("SELECT 1 --c\rDELETE t").line, 1);
        assert_eq!(blocked("SELECT 1\r\rDELETE t").line, 1);
        assert_eq!(blocked("SELECT 1 --c\r\nDELETE t").line, 2);
        assert_eq!(blocked("SELECT 1 --c\nDELETE t").line, 2);
    }

    // What these spellings hid from every pass: each was run on the servers, and reached them.
    #[test]
    fn nothing_is_hidden_by_a_comment_a_number_or_a_space() {
        let statements = [
            ("COMMIT", "COMMIT is not allowed"),
            ("KILL 99999", "KILL is not allowed"),
            ("WAITFOR DELAY '00:00:01'", "WAITFOR is not allowed"),
            ("DELETE dbo.T", "DELETE dbo.T would"),
            ("INSERT t VALUES (1)", "INSERT t would"),
            ("UPDATE t SET a = 1", "UPDATE t would"),
            ("DROP TABLE t", "DROP TABLE t would"),
            ("EXEC sp_no_such_proc", "EXEC sp_no_such_proc isn't on"),
            ("DBCC NOSUCHCOMMAND", "DBCC NOSUCHCOMMAND isn't on"),
        ];
        let mut before: Vec<String> = [
            "SELECT 1 --c\r",
            "SELECT 1 --c\r\r",
            "SELECT 1e",
            "SELECT 1e5",
            "SELECT 1e+5",
            "SELECT $1",
            "SELECT $.5",
            "SELECT $ 1",
            "SELECT $-1",
            "SELECT $ +1.5",
            "SELECT £1",
            "SELECT £ 1",
            "SELECT £",
            "SELECT \\1",
            "SELECT \\ 1",
            "SELECT \\",
        ]
        .map(str::to_owned)
        .to_vec();
        for space in spaces() {
            before.push(format!("SELECT 1 {space}"));
            before.push(format!("SELECT 1{space}"));
            before.push(format!("SELECT 1 AS a{space}"));
            before.push(format!("DECLARE @x int SELECT @x{space}"));
        }
        for start in &before {
            for (statement, reason) in statements {
                let sql = format!("{start}{statement}");
                let b = blocked(&sql);
                assert!(b.reason.starts_with(reason), "{sql:?}: {}", b.reason);
            }
        }
        // A plain number takes the `E` of `EXEC` for its exponent (the servers read `1E` and an
        // alias `XEC`, and a name after that is their syntax error), and hex what is hex.
        for (start, keyword) in [
            ("SELECT 1", "DELETE t"),
            ("SELECT 1", "COMMIT"),
            ("SELECT 1.", "DELETE t"),
            ("SELECT .5", "DELETE t"),
            ("SELECT 1.5", "WAITFOR DELAY '00:00:01'"),
            ("SELECT 0x", "INSERT t VALUES (1)"),
            ("SELECT 0x", "KILL 1"),
            ("SELECT 0X1F", "KILL 1"),
            // A backslash at a line's end goes on with the literal, whose last digit this is.
            ("SELECT 0xAA\\\nA", "INSERT t VALUES (1)"),
            ("SELECT 0xAA\\\r\nA", "KILL 1"),
            ("SELECT 0x\\\n", "KILL 1"),
            ("SELECT 0xAA\\\nBB\\\nC", "WAITFOR DELAY '00:00:01'"),
        ] {
            blocked(&format!("{start}{keyword}"));
        }
        // Between the words of a statement as well.
        for space in spaces() {
            let b = blocked(&format!("DELETE{space}dbo.T"));
            assert_eq!(b.reason, "DELETE dbo.T would write", "{space:?}");
            let b = blocked(&format!("DROP{space}TABLE{space}dbo.T"));
            assert_eq!(b.reason, "DROP TABLE dbo.T would write", "{space:?}");
            allowed(&format!("DROP{space}TABLE{space}#t"));
        }
        // And at a batch's start, where a word is a procedure's name.
        allowed("\u{A0}SELECT 1");
        allowed("--c\rSELECT 1");
        allowed("\u{0}SELECT\u{B}1");
        assert!(
            blocked("\u{A0}sp_x")
                .reason
                .starts_with("sp_x starts the batch")
        );
    }

    #[test]
    fn noexec_under_check_is_seen_past_a_comment_a_number_or_a_space() {
        let compile_only = Policy {
            writes: true,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        for sql in [
            "SELECT 1 --c\rSET NOEXEC OFF SELECT 2",
            "SET NOEXEC\u{A0}OFF SELECT 1",
            "SET\u{A0}NOEXEC OFF SELECT 1",
            "SET\u{B}NOEXEC\u{B}OFF SELECT 1",
            "SELECT 1NOEXEC",
        ] {
            let b = check(sql, compile_only).expect_err(sql);
            assert!(b.reason.starts_with("SET NOEXEC can't"), "{sql:?}");
        }
    }

    // A read that only looks like the shapes above still passes: a false refusal is a defect too.
    #[test]
    fn numbers_and_spaces_keep_what_was_legal() {
        for sql in [
            "SELECT 1e5, 1E+5, 1.5e-5, 0xFF, 0XAB, 0x, $1.50, $.5, £1, 1., .5",
            "SELECT 0xDELETE FROM t",
            "SELECT $1eDELETE",
            "SELECT 1EXEC",
            "SELECT $ a, £ b, \\ c, $ 1 AS d",
            "SELECT a$DELETE, b1DELETE, _DELETE FROM t",
            "SELECT 1 AS é, [a\u{A0}DELETE b], 'c\u{A0}DELETE d' FROM t",
            "SELECT $action, $partition.f(1)",
            "SELECT TOP 1PERCENT a FROM t WHERE a=1AND b=2OR c=3",
            "SELECT a FROM t\r\nWHERE b = 1 -- DELETE x\r\nAND c = 2",
            "SELECT\u{A0}1\u{3000}AS\u{2003}x",
            "CREATE TABLE #t(a int)\u{A0}INSERT\u{A0}#t\u{A0}VALUES(1)\u{85}DELETE\u{200B}#t",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn the_cost_and_session_rules_read_past_every_space() {
        const F: &str = "dm_db_index_physical_stats";
        for space in spaces() {
            for sql in [
                format!("SELECT * FROM sys{space}.{F}(NULL,NULL,NULL,NULL,'DETAILED')"),
                format!("SELECT * FROM sys.{space}{F}(NULL,NULL,NULL,NULL,'DETAILED')"),
                format!("SELECT * FROM sys.{F}{space}(NULL,NULL,NULL,NULL,'DETAILED')"),
                format!("SELECT * FROM sys.{F}({space}NULL,NULL,NULL,NULL,'DETAILED')"),
                format!("SELECT * FROM sys.{F}(NULL{space},NULL,NULL,NULL,'DETAILED')"),
                format!("SELECT * FROM sys.{F}(NULL,NULL,NULL,NULL,{space}'DETAILED')"),
                format!("SELECT * FROM sys.{F}(NULL,NULL,NULL,NULL,'DETAILED'{space})"),
                format!("SELECT{space}*{space}FROM sys.{F}(NULL,NULL,NULL,NULL,'DETAILED')"),
            ] {
                let b = blocked(&sql);
                assert!(b.reason.ends_with("in every database"), "{sql:?}");
            }
            for (sql, what) in [
                (format!("SET{space}AUTOPILOT ON"), "SET AUTOPILOT"),
                (format!("SET AUTOPILOT{space}ON"), "SET AUTOPILOT"),
                (
                    format!("SET{space}IDENTITY_INSERT #t ON"),
                    "SET IDENTITY_INSERT",
                ),
                (format!("OPEN{space}SYMMETRIC KEY k"), "OPEN SYMMETRIC KEY"),
                (format!("OPEN SYMMETRIC{space}KEY k"), "OPEN SYMMETRIC KEY"),
                (format!("OPEN{space}MASTER{space}KEY"), "OPEN MASTER KEY"),
            ] {
                let b = check(&sql, MCP).expect_err(&sql);
                assert_eq!(b.reason, state_reason(what), "{sql:?}");
            }
        }
        for sql in [
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, --x\rNULL,NULL,NULL,'DETAILED')",
            "SELECT * --x\rFROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
        ] {
            let b = blocked(sql);
            assert!(b.reason.ends_with("in every database"), "{sql:?}");
        }
        for sql in [
            "SELECT 1 --c\rSET AUTOPILOT ON",
            "SELECT 1SET AUTOPILOT ON",
            "SELECT 1\u{A0}SET AUTOPILOT ON",
        ] {
            let b = check(sql, MCP).expect_err(sql);
            assert_eq!(b.reason, state_reason("SET AUTOPILOT"), "{sql:?}");
        }
    }

    // The servers compare a name, this mode and every word they don't reserve by a collation, which
    // ignores or folds these. All of them were run: each took the name, the mode or the statement.
    #[test]
    fn what_a_collation_ignores_is_seen_where_a_rule_goes_by_a_name() {
        for sql in [
            "SELECT * FROM sys.dm_db_index_physical_stats\u{200D}(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.[dm_db_index_physical_stats\u{200D}](NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM [sys\u{200D}].dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys\u{200D}.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM \u{FF53}ys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DE\u{200D}TAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DETAILED\u{FEFF}')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED\u{0}')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DETAILED\u{0}zz')",
            // Small capitals and letters the servers have no weight for, in the name and the mode.
            "SELECT * FROM sys.dm_db_\u{26A}ndex_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM s\u{28F}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM [s\u{28F}s].dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats\u{218}(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM [sys\u{218}].dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM \u{FF53}ys.\u{FF44}m_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DETA\u{26A}LED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DE\u{218}TAILED')",
            // By best fit, in a string without the N: not the collation's doing.
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'D\u{112}TAILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETA\u{131}LED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DE\u{166}AILED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'\u{FF24}ETAILED')",
            // The parameter is nvarchar(20), and the servers cut what is longer.
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED            zz')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DETAILED            zz')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'DETAILED\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}\u{218}zz')",
        ] {
            let b = blocked(sql);
            assert!(b.reason.contains("'DETAILED'"), "{sql:?}: {}", b.reason);
        }
        for sql in [
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,N'SAMP\u{200D}LED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'S\u{100}MPLED')",
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'SAMPLED             zz')",
        ] {
            let b = blocked(sql);
            assert!(b.reason.contains("'SAMPLED'"), "{sql:?}: {}", b.reason);
        }
        // 21 characters: the servers' error 2561, so there is nothing to stop.
        allowed("SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED zz')");
        allowed("SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'LIMITED')");
        allowed(
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'L\u{131}MITED')",
        );

        for (sql, what) in [
            ("SET AUTOPILOT\u{200D} ON", "SET AUTOPILOT"),
            ("SET AUTO\u{200D}PILOT ON", "SET AUTOPILOT"),
            ("SET AUTOPILOT\u{218} ON", "SET AUTOPILOT"),
            ("SET AUTOP\u{26A}LOT ON", "SET AUTOPILOT"),
            ("OPEN SYMMETRIC\u{200D} KEY k", "OPEN SYMMETRIC KEY"),
            ("OPEN S\u{28F}MMETRIC KEY k", "OPEN SYMMETRIC KEY"),
            ("OPEN SYMMETRIC\u{218} KEY k", "OPEN SYMMETRIC KEY"),
            ("OPEN MASTER\u{200D} KEY", "OPEN MASTER KEY"),
            ("OPEN MASTE\u{280} KEY", "OPEN MASTER KEY"),
            ("OPEN MASTER\u{218} KEY", "OPEN MASTER KEY"),
            ("OPEN MA\u{FB06}ER KEY", "OPEN MASTER KEY"),
        ] {
            let b = check(sql, MCP).expect_err(sql);
            assert_eq!(b.reason, state_reason(what), "{sql:?}");
            assert_eq!(check(sql, READ_ONLY), Ok(()), "{sql:?}");
        }
        // These are the servers' errors 102 and 195, whatever the session would have held.
        for sql in ["OPEN SYMMETRIC KEY\u{FEFF} k", "SET \u{FF21}UTOPILOT ON"] {
            assert_eq!(check(sql, MCP), Ok(()), "{sql:?}");
        }

        for compile_only in [
            Policy {
                writes: true,
                compile_only: true,
                reused_session: false,
                lock_timeout: 10,
                snapshot: false,
            },
            Policy {
                writes: false,
                compile_only: true,
                reused_session: false,
                lock_timeout: 10,
                snapshot: false,
            },
        ] {
            for sql in [
                "SET NOEXEC\u{200D} OFF SELECT 1",
                "SET NO\u{200D}EXEC OFF SELECT 1",
                "SET NOEXEC\u{218} OFF SELECT 1",
                "SET NOE\u{1F00}XEC OFF SELECT 1",
                "SET NOEXEC\u{400} OFF SELECT 1",
                "SET NOEXE\u{218}C OFF SELECT 1",
                "SET \u{218}NOEXEC OFF SELECT 1",
                "SET NOEXEC\u{3400} OFF SELECT 1",
                "SET \u{274}OEXEC OFF SELECT 1",
                "SET N\u{153}XEC OFF SELECT 1",
                "IF 1=0 SET \u{274}OEXEC OFF; SELECT 1",
            ] {
                let b = check(sql, compile_only).expect_err(sql);
                assert!(b.reason.starts_with("SET NOEXEC can't"), "{sql:?}");
            }
            // The servers' error 195.
            for sql in [
                "SET \u{FF2E}\u{FF2F}\u{FF25}\u{FF38}\u{FF25}\u{FF23} OFF",
                "SET NOEXEC\u{301} OFF",
                "SET \u{207F}OEXEC OFF",
            ] {
                assert_eq!(check(sql, compile_only), Ok(()), "{sql:?}");
            }
        }

        // Words the servers don't reserve, each of which they took as the statement.
        for (sql, reason) in [
            ("SELECT 1 SEND\u{200D} ON CONVERSATION @x", "SEND is not"),
            ("SELECT 1 SEND\u{218} ON X @x", "SEND is not"),
            ("SELECT 1 SE\u{274}D ON X @x", "SEND is not"),
            ("SELECT 1 END CONVERSATION\u{218} @x", "CONVERSATION is not"),
            ("SELECT 1 END CO\u{274}VERSATION @x", "CONVERSATION is not"),
            ("SELECT 1; DISABLE\u{218} TRIGGER t", "DISABLE is not"),
            ("SELECT 1; D\u{26A}SABLE TRIGGER t", "DISABLE is not"),
            ("SELECT 1; DISABLE\u{1F00} TRIGGER t", "DISABLE is not"),
            ("SELECT 1; ENABLE\u{218} TRIGGER t", "ENABLE is not"),
            ("SELECT 1; E\u{274}ABLE TRIGGER t", "ENABLE is not"),
            ("SELECT 1; RECEIVE\u{218} * FROM q", "RECEIVE is not"),
            ("SELECT 1; \u{280}ECEIVE * FROM q", "RECEIVE is not"),
            (
                "SELECT 1; MERGE\u{218} dbo.t USING s ON 1=1",
                "MERGE is not",
            ),
            (
                "SELECT 1; MERGE\u{218} #t USING s ON 1=1",
                "MERGE #t is read",
            ),
            (
                "SELECT NEXT\u{200D} VALUE FOR s",
                "NEXT VALUE FOR s advances",
            ),
            (
                "SELECT NEXT VALUE\u{200D} FOR s",
                "NEXT VALUE FOR s advances",
            ),
            (
                "SELECT NEXT\u{218} VALUE FOR s",
                "NEXT VALUE FOR s advances",
            ),
            ("SELECT NEXT VA\u{29F}UE FOR s", "NEXT VALUE FOR s advances"),
            ("SELECT \u{274}EXT VALUE FOR s", "NEXT VALUE FOR s advances"),
            ("SELECT 1 BEGIN DIALOG\u{200D} @x", "BEGIN DIALOG would"),
            ("SELECT 1 BEGIN DIALOG\u{218} @x", "BEGIN DIALOG would"),
            ("SELECT 1 BEGIN D\u{26A}ALOG @x", "BEGIN DIALOG would"),
        ] {
            let b = blocked(sql);
            assert!(b.reason.starts_with(reason), "{sql:?}: {}", b.reason);
        }
    }

    // Measured on both servers with `SET NOEXE<c>C OFF` over the BMP; the live test
    // `the_servers_ignore_what_the_guard_ignores` holds the table against them.
    #[test]
    fn the_table_of_what_a_word_ignores_is_sorted_and_whole() {
        let mut count = 0;
        let mut last = None;
        for &(from, to) in IGNORED_IN_A_WORD {
            assert!(from <= to, "{from:X}-{to:X}");
            assert!(last.is_none_or(|l| l < from), "{from:X} after {last:X?}");
            last = Some(to);
            count += usize::from(to - from) + 1;
        }
        assert_eq!((IGNORED_IN_A_WORD.len(), count), (173, 10_700));
        for &(from, to) in IGNORED_IN_A_WORD {
            for c in [from, to] {
                assert!(
                    ignored_in_a_word(char::from_u32(c.into()).unwrap()),
                    "{c:X}"
                );
            }
        }
        for c in [
            '\u{0}',
            'a',
            '\u{1F5}',
            '\u{1FA}',
            '\u{221}',
            '\u{301}',
            '\u{65F6}',
            '\u{4E00}',
            '\u{3042}',
            '\u{628}',
            '\u{915}',
            '\u{E01}',
            '\u{FFFF}',
            '\u{10000}',
            '\u{1F600}',
        ] {
            assert!(!ignored_in_a_word(c), "{c:?}");
        }
        // Those `_100` collations ignore as well, unmeasured in the parser.
        for c in ['\u{200C}', '\u{B3C}', '\u{B3D}', '\u{DCA}', '\u{ECC}'] {
            assert!(ignored_in_a_word(c), "{c:?}");
        }
    }

    #[test]
    fn a_batch_that_starts_with_a_dot_or_a_temp_name_is_an_implicit_call() {
        const NOT_LISTED: &str = "starts the batch, so SQL Server would run it";
        for sql in [
            ".sqlh_nope",
            "..sqlh_nope",
            "...sqlh_nope",
            ". sqlh_nope",
            "/*c*/.sqlh_nope",
            ".[sqlh_nope]",
            ".#sqlh_nope",
            "##sqlh_nope",
            "##sqlh_nope 1",
            "#sqlh_nope",
            "#sqlh_nope 1",
        ] {
            let b = blocked(sql);
            assert!(b.reason.contains(NOT_LISTED), "{sql:?}: {}", b.reason);
            assert!(several_outputs(sql), "{sql:?}");
        }
        // Only `sys.` and `master.` qualify a listed name, so its argument check isn't skipped.
        for sql in [
            ".sp_who",
            "..sp_who",
            "...sp_who",
            ".sp_spaceused 'a', 'true'",
        ] {
            let b = blocked(sql);
            assert!(b.reason.contains("only a bare"), "{sql:?}: {}", b.reason);
        }
        // Labels the servers take, and an `EXEC` of the same name stays refused.
        for sql in ["#a: SELECT 1 AS x", "##a: SELECT 1 AS x"] {
            allowed(sql);
        }
        assert!(
            blocked("EXEC ##sqlh_nope 1")
                .reason
                .contains("isn't on sqlh's list")
        );
    }

    #[test]
    fn add_signature_and_classification_are_refused_where_they_stand() {
        for (sql, what) in [
            (
                "SELECT 1 a; ADD SIGNATURE TO dbo.p BY CERTIFICATE c",
                "ADD SIGNATURE would write",
            ),
            (
                "ADD SIGNATURE TO dbo.p BY CERTIFICATE c",
                "ADD SIGNATURE would write",
            ),
            (
                "SELECT 1 a; add /*c*/ signature\nto p by certificate c",
                "ADD SIGNATURE would write",
            ),
            (
                "SELECT 1 a; ADD SIGNATURE\u{218} TO p BY CERTIFICATE c",
                "ADD SIGNATURE would write",
            ),
            (
                "SELECT 1 a; ADD COUNTER SIGNATURE TO p BY CERTIFICATE c",
                "ADD COUNTER SIGNATURE would write",
            ),
            (
                "SELECT 1 a; ADD COUNTER\u{218} SIGNATURE TO p BY CERTIFICATE c",
                "ADD COUNTER SIGNATURE would write",
            ),
            (
                "SELECT 1 a; ADD SENSITIVITY CLASSIFICATION TO t.c WITH (LABEL = 'a')",
                "ADD SENSITIVITY CLASSIFICATION would write",
            ),
            (
                "SELECT 1 a; ADD SENSITIVITY CLA\u{DF}IFICATION TO t.c WITH (LABEL = 'a')",
                "ADD SENSITIVITY CLASSIFICATION would write",
            ),
        ] {
            assert_eq!(blocked(sql).reason, what, "{sql:?}");
        }
        for sql in [
            "ALTER TABLE #t ADD signature int",
            "ALTER TABLE #t ADD signature int, counter int",
            "ALTER TABLE #t ADD counter signature",
            "ALTER TABLE #t ADD a int",
            "SELECT signature, sensitivity FROM t",
        ] {
            allowed(sql);
        }
        // It is no output of its own, as `ALTER TABLE #t ADD a int` shows it mustn't be.
        assert!(!several_outputs("ALTER TABLE #t ADD a int"));
    }

    #[test]
    fn a_sign_after_an_exponent_or_a_currency_sign_hides_nothing() {
        for prefix in [
            "1e", "1E", "1.e", "1.5e", ".5e", "$", "$ ", "$   ", "\\", "\\ ", "£", "£ ", "€",
            "\u{FF04}",
        ] {
            let sql = format!("SELECT {prefix}--1 DELETE dbo.T WHERE 1=1");
            let b = blocked(&sql);
            assert_eq!(b.reason, "DELETE dbo.T would write", "{sql:?}");
        }
        // Here the server does read a comment, and runs nothing after it.
        for sql in [
            "SELECT 1e+--1 DELETE dbo.T",
            "SELECT 1e---1 DELETE dbo.T",
            "SELECT $+--1 DELETE dbo.T",
            "SELECT $---1 DELETE dbo.T",
            "SELECT $ ---1 DELETE dbo.T",
            "SELECT 0x--1 DELETE dbo.T",
            "SELECT 1e --1 DELETE dbo.T",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn what_only_counts_output_goes_by_the_servers_comparison_too() {
        // A stopped count mustn't take these for silent: each runs as the statement or option.
        for sql in [
            "SELECT 1 RECEIVE\u{218} * FROM q",
            "SELECT 1 M\u{1F00}ERGE t USING s ON 1=1 WHEN MATCHED THEN DELETE;",
            "SET SHOW\u{200D}PLAN_XML ON",
            "SET SHOWPLAN\u{200D}_XML ON",
            "SET SHOWPLAN_ALL\u{218} ON",
            "SET S\u{29C}OWPLAN_TEXT ON",
        ] {
            assert!(several_outputs(sql), "{sql:?}");
        }
        for sql in [
            "SET SHOW\u{200D}PLAN_XML ON",
            "SET SHOWPLAN\u{200D}_XML ON",
            "SET SHOWPLAN_ALL\u{218} ON",
            "SET S\u{29C}OWPLAN_TEXT ON",
        ] {
            assert!(sets_output_modes(sql), "{sql:?}");
        }
        for sql in [
            "SET XACT_ABORT\u{200D} ON",
            "SET X\u{200D}ACT_ABORT ON",
            "SET XACT_A\u{299}ORT ON",
            "SET XACT_ABORT\u{218} ON",
        ] {
            assert!(mentions_xact_abort(sql), "{sql:?}");
        }
        assert!(!mentions_xact_abort("SELECT XACT_ABORT\u{65F6} FROM t"));
    }

    // Past MAX_STATS_NAMED by a spelling of the name too, or that bound on the scan's work is lost.
    #[test]
    fn the_stats_scan_counts_the_name_however_it_is_spelled() {
        for spelled in [
            "dm_db_index_physical_stats\u{200D}",
            "dm_db_\u{26A}ndex_physical_stats",
        ] {
            let sql = format!(
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, {}",
                format!("{spelled}( ").repeat(MAX_STATS_NAMED + 1)
            );
            assert!(
                blocked(&sql).reason.contains("name it more than"),
                "{sql:?}"
            );
        }
        // Without its `(` it starts no scan, so a name beyond ASCII, which spells this one, doesn't
        // use up the limit.
        let columns = "\u{5217} + ".repeat(MAX_STATS_NAMED + 1);
        allowed(&format!(
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, (SELECT {columns}1), 1, 1, 'LIMITED')"
        ));
    }

    #[test]
    fn a_name_goes_by_its_ascii_letters_alone() {
        const NAME: &str = "dm_db_index_physical_stats";
        for (name, object) in [
            // Measured: each resolves under Latin1_General_100_CI_AI, and U+FB06 under the usual
            // collation as well.
            ("s\u{FD}s", "SYS"),
            ("s\u{FD}\u{301}s", "SYS"),
            ("\u{24C8}ys", "SYS"),
            ("dm_db_\u{ED}ndex_physical_stats", PHYSICAL_STATS),
            ("dm_db_index_physical_\u{FB06}ats", PHYSICAL_STATS),
            // Several at once.
            ("s\u{FD}\u{15B}", "SYS"),
            (
                "\u{1E0D}m_\u{1E0D}b_\u{ED}nd\u{E9}x_ph\u{FD}s\u{ED}c\u{E0}l_st\u{E0}ts",
                PHYSICAL_STATS,
            ),
            // Not measured, and no table's business: Turkish, whose I and i aren't each other's, and
            // beyond the BMP, which a word can't hold and a quoted name can.
            ("DM_DB_\u{130}NDEX_PHYSICAL_STATS", PHYSICAL_STATS),
            ("DM_DB_\u{131}NDEX_PHYSICAL_STATS", PHYSICAL_STATS),
            ("\u{1D42C}ys", "SYS"),
            ("sy\u{1D42C}", "SYS"),
            // A character can stand for more letters, or for none.
            ("\u{E9}", "SYS"),
            ("\u{E9}", PHYSICAL_STATS),
            ("sys\u{E9}", "SYS"),
            ("\u{E9}sys", "SYS"),
            ("sy\u{E9}s", "SYS"),
            ("s\u{E9}", "SYS"),
            ("\u{E9}s", "SYS"),
            ("dm_\u{E9}_stats", PHYSICAL_STATS),
            // Any case, trailing spaces, with what is ignored after them.
            ("SYS", "SYS"),
            ("s\u{FD}S  ", "SYS"),
            ("sys \u{200D}", "SYS"),
            ("sys \u{200D} ", "SYS"),
            (NAME, PHYSICAL_STATS),
        ] {
            assert!(names(name, object), "{name:?} as {object}");
        }
        for (name, object) in [
            ("", "SYS"),
            ("sy", "SYS"),
            ("sysx", "SYS"),
            ("x\u{E9}", "SYS"),
            ("\u{E9}x", "SYS"),
            ("s\u{E9}x", "SYS"),
            ("ss\u{E9}y", "SYS"),
            ("s y\u{E9}s", "SYS"),
            ("\u{E9} sys", "SYS"),
            ("sysy\u{E9}", "SYS"),
            ("Sales", "SYS"),
            ("Sales\u{E9}", "SYS"),
            ("Syst\u{E8}me", "SYS"),
            // Measured: a control character resolves in neither collation's database.
            ("sy\u{1}s", "SYS"),
            ("sys\u{7F}", "SYS"),
            // The first letters are the first letters.
            ("db_index_physical_stats", PHYSICAL_STATS),
            // A letter out of its order.
            ("\u{E9}ss\u{E9}", PHYSICAL_STATS),
            ("stats_\u{E9}dm", PHYSICAL_STATS),
            ("dm_db_\u{ED}ndice_physical_stats", PHYSICAL_STATS),
            ("dm_db_index_operational_stats", PHYSICAL_STATS),
            ("dm_db_\u{ED}ndex_operational_stats", PHYSICAL_STATS),
            ("dm_db_index_physical_stats_\u{E9}", PHYSICAL_STATS),
            // Past the length the servers take in a name (error 103), and the bound on the cost.
            ("\u{E9}".repeat(193).as_str(), PHYSICAL_STATS),
            (format!("sys{}", " ".repeat(382)).as_str(), "SYS"),
        ] {
            assert!(!names(name, object), "{name:?} as {object}");
        }
        assert!(names(&"\u{E9}".repeat(192), PHYSICAL_STATS));

        // Every name up to six characters over these, against the rule written the slow way: which
        // of the object's letters can have been spelled, after each character.
        let by_states = |name: &str, object: &str| {
            let name = name.trim_end_matches(' ');
            let letters = object.as_bytes();
            let mut states = vec![false; letters.len() + 1];
            states[0] = true;
            for c in name.chars() {
                let mut next = vec![false; letters.len() + 1];
                for i in (0..states.len()).filter(|&i| states[i]) {
                    if !c.is_ascii() {
                        next[i..].fill(true);
                    } else if c == ' ' {
                        next[i] |= i == letters.len();
                    } else if letters
                        .get(i)
                        .is_some_and(|l| l.eq_ignore_ascii_case(&(c as u8)))
                    {
                        next[i + 1] = true;
                    }
                }
                states = next;
            }
            states[letters.len()]
        };
        for (object, alphabet) in [
            ("SYS", ['s', 'Y', 'x', ' ', '\u{E9}', '\u{1}']),
            ("ABAB", ['a', 'B', 'x', ' ', '\u{E9}', '\u{7F}']),
            ("A_A", ['a', '_', 'x', ' ', '\u{1D42C}', '\u{301}']),
        ] {
            let mut names_of_this_length = vec![String::new()];
            for _ in 0..=6 {
                for name in &names_of_this_length {
                    assert_eq!(
                        names(name, object),
                        by_states(name, object),
                        "{name:?} {object}"
                    );
                }
                names_of_this_length = names_of_this_length
                    .iter()
                    .flat_map(|name| alphabet.map(|c| format!("{name}{c}")))
                    .collect();
            }
        }

        // In one letter's place and in two: every code point in `SYS`, and one in 13 in the long
        // name, which holds what was swept there.
        for object in ["SYS", PHYSICAL_STATS] {
            for at in 0..object.len() {
                for c in (0x80..=0xFFFF)
                    .step_by(if object == "SYS" { 1 } else { 13 })
                    .chain([0x10000, 0x1D42C, 0x10FFFF])
                    .filter_map(char::from_u32)
                {
                    let spelled = format!("{}{c}{}", &object[..at], &object[at + 1..]);
                    assert!(names(&spelled, object), "{spelled:?}");
                    if at + 2 <= object.len() {
                        let spelled = format!("{}{c}{}", &object[..at], &object[at + 2..]);
                        assert!(names(&spelled, object), "{spelled:?}");
                    }
                }
            }
        }
    }

    // Decision 30(d), by every shape a name can come in. The swept list of 893 spellings went
    // through the exe; these stand for it here, since no server of that collation stays around.
    #[test]
    fn an_accent_doesnt_hide_the_scan_of_every_database() {
        const CALL: &str = "(NULL,NULL,NULL,NULL,'DETAILED')";
        for name in [
            "s\u{FD}s.dm_db_index_physical_stats",
            "s\u{FD}\u{301}s.dm_db_index_physical_stats",
            "[s\u{FD}s].dm_db_index_physical_stats",
            "\"s\u{FD}s\".[dm_db_index_physical_stats]",
            "[\u{24C8}ys].dm_db_index_physical_stats",
            "sys.dm_db_\u{ED}ndex_physical_stats",
            "sys.[dm_db_\u{ED}ndex_physical_stats]",
            "s\u{FD}s.dm_db_\u{ED}ndex_physical_\u{E5}tats",
            "sys.dm_db_index_physical_\u{FB06}ats",
            "sys.[DM_DB_\u{130}NDEX_PHYSICAL_STATS]",
            "[\u{1D42C}ys].dm_db_index_physical_stats",
            // A database in front, which reaches it from any database on the server.
            "sqlh_scratch.s\u{FD}s.dm_db_index_physical_stats",
            "[some db].[s\u{FD}s].[dm_db_index_physical_stats]",
            "master.sys.dm_db_\u{ED}ndex_physical_stats",
        ] {
            let sql = format!("SELECT * FROM {name}{CALL}");
            let b = blocked(&sql);
            assert_eq!(b.reason, STATS_DETAILED, "{sql:?}");
            assert!(!b.lifted_by_write, "{sql:?}");
            let b = blocked(&format!("SELECT * FROM {name}(DEFAULT,1,1,1,N'sampled')"));
            assert_eq!(b.reason, STATS_SAMPLED, "{name:?}");
        }

        for sql in [
            // Another function, by a letter of ASCII.
            "SELECT * FROM s\u{FD}s.dm_db_index_operational_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM s\u{FD}s.dm_db_index_usage_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.dm_db_\u{ED}ndice_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            // The server answers these with 208: `sys` isn't their schema, whatever came before.
            "SELECT * FROM sys.objects o, dbo.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys.objects o CROSS APPLY dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM sys..dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            // Another schema, with ASCII letters of its own.
            "SELECT * FROM Sales_\u{E9}.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM [Syst\u{E8}me].[dm_db_\u{ED}ndex_physical_stats](NULL,NULL,NULL,NULL,'DETAILED')",
            // A scoped call, and what doesn't scan.
            "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(DB_ID(),NULL,NULL,NULL,'DETAILED')",
            "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(7,NULL,NULL,NULL,'SAMPLED')",
            "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'LIMITED')",
            "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,NULL)",
            "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,@m)",
            // Names that spell it under this reading, but aren't its call.
            "SELECT \u{E9}.\u{E9} FROM \u{E9}",
            "SELECT \u{5217}.\u{5217}, [\u{5217}].[\u{5217}] FROM \u{8868}.\u{8868}",
            "SELECT * FROM \u{8868}.\u{95A2}\u{6570}(1, 2, 3, 4, 'DETAILED')",
            "SELECT * FROM \u{8868}.\u{95A2}\u{6570}(NULL, 2, 3, 4)",
            "SELECT * FROM \u{8868}.\u{95A2}\u{6570}(NULL, 2, 3, 4, N'\u{8A73}\u{7D30}')",
        ] {
            allowed(sql);
        }
        // What this reading costs: a function whose schema and name have no letter of ASCII to tell
        // them apart, called with a NULL first and one of these modes as its fifth argument.
        let b = blocked("SELECT * FROM \u{8868}.\u{95A2}\u{6570}(NULL, 2, 3, 4, 'DETAILED')");
        assert_eq!(b.reason, STATS_DETAILED);
    }

    // A name beyond ASCII can be the `sys`, so a lookahead from each would read such text twice.
    #[test]
    fn a_name_beyond_ascii_costs_no_lookahead() {
        let n = 100_000;
        for (unit, tokens) in [
            ("sys.sys.", 4),
            ("\u{E9}.\u{E9}.", 4),
            ("[\u{E9}].[\u{E9}].", 4),
            ("\u{E9} ", 1),
            ("\u{E9}.\u{E9}(1) ", 6 + 1),
            // The scan's own reads, up to the `)`.
            ("\u{E9}.\u{E9}(NULL,1,1,1,1) ", 14 + 10),
        ] {
            let sql = format!("SELECT {}", unit.repeat(n));
            allowed(&sql);
            let work = work_of(&sql);
            assert!(work < tokens * n as u64 + 100, "{unit:?}: {work}");
        }
        // The limit on a scan holds as it does for the name itself.
        let sql = format!("SELECT * FROM {}", "\u{E9}.\u{E9}(NULL, ".repeat(250_000));
        assert!(blocked(&sql).reason.contains("name it more than"));
        assert!(work_of(&sql) < 100, "{}", work_of(&sql));
    }

    // Each is refused the same way past the word's bound: error 103, whatever follows, so the
    // comparison needn't read such a word, which is what bounds its cost.
    #[test]
    fn a_word_too_long_to_be_a_name_is_read_as_no_keyword() {
        let in_bounds = format!("SET NOEXEC{} OFF", "\u{218}".repeat(122));
        let over = format!("SET NOEXEC{} OFF", "\u{218}".repeat(200));
        let compile_only = Policy {
            writes: true,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        assert!(check(&in_bounds, compile_only).is_err());
        assert_eq!(check(&over, compile_only), Ok(()));
        allowed(&format!("SELECT 1 AS SEND{}", "\u{200D}".repeat(200)));
    }

    // A false refusal is a defect, and folding must take none away either: only what a match
    // refuses goes by the fold. A batch that starts with a word the fold reads as a statement's is
    // still a procedure call to the server, so it stays refused as one.
    #[test]
    fn the_fold_leaves_real_names_alone_and_weakens_nothing() {
        for sql in [
            "SELECT UPDATE\u{65F6}\u{95F4}, DELETE\u{00E9}, \u{00E9}COMMIT FROM t",
            "SELECT SEND\u{65F6}\u{95F4}, DISABLE\u{00E9}, RECEIVE\u{4E00}, NOEXEC\u{0915} FROM t",
            "SELECT \u{0645}\u{062A}\u{0646}, \u{0E01}, \u{0628} FROM t",
            // The servers' reserved words are exact, so with an accent or a joiner these are names:
            // each is a column to `SELECT 1 AS <name>` on both servers.
            "SELECT TOP 1 Id AS Dele\u{301}te FROM dbo.Users",
            "SELECT TOP 1 Id AS Upda\u{301}te, Reputation FROM dbo.Users",
            "SELECT TOP 1 Id AS Inse\u{301}rt FROM dbo.Users",
            "SELECT TOP 1 Id AS In\u{301}to FROM dbo.Users",
            "SELECT TOP 1 Id AS Dro\u{301}p FROM dbo.Users",
            "SELECT TOP 1 Id AS De\u{301}ny FROM dbo.Users",
            "SELECT TOP 1 Id AS Sa\u{301}ve FROM dbo.Users",
            "SELECT TOP 1 Id AS Gra\u{301}nt FROM dbo.Users",
            "SELECT TOP 1 Id AS \u{FF33}\u{FF21}\u{FF36}\u{FF25} FROM dbo.Users",
            "SELECT TOP 1 Id AS DELETE\u{200D}, COMMIT\u{218} FROM dbo.Users",
            // Not reserved, but these are no spelling of them.
            "SELECT TOP 1 Id AS Se\u{301}nd, Me\u{301}rge FROM dbo.Users",
            "SELECT TOP 1 Id AS \u{FF33}\u{FF25}\u{FF2E}\u{FF24} FROM dbo.Users",
        ] {
            allowed(sql);
        }
        for (first, shown) in [("SELECT", "SELECT\u{200D}"), ("PRINT", "PRINT\u{200D}")] {
            let sql = format!("{first}\u{200D} 1");
            let b = blocked(&sql);
            assert!(
                b.reason.starts_with(&format!("{shown} starts the batch")),
                "{sql:?}: {}",
                b.reason
            );
        }
        // The list goes by exact spelling, so a name the fold would read as listed isn't listed.
        assert!(
            blocked("EXEC sp_who\u{200D}")
                .reason
                .contains("isn't on sqlh's list")
        );
        // Nor does a word the fold reads as a statement's end the argument check's scan.
        blocked("EXEC sp_configure SELECT\u{200D}, 1");
        blocked("EXEC sp_spaceused N'a', SELECT\u{200D}");
        // Nor does a scratch target count where the word before it only folds to the keyword.
        blocked("ALTER TABLE\u{200D} #t ADD a int");
        blocked("DROP TABLE\u{200D} #t");
    }

    const REPEAT_MARKS: [char; 8] = [
        '\u{651}', '\u{3031}', '\u{309D}', '\u{30FC}', '\u{30FD}', '\u{FE7C}', '\u{FE7D}',
        '\u{FF70}',
    ];

    // Every word the guard compares by the servers' comparison (DESIGN.md §7). In the second of two
    // letters that match a mark reads as the word, and in any other letter's place it doesn't:
    // `CLASSIFICATION`, `SYMMETRIC`, `UNCOMMITTED`, `READUNCOMMITTED` and `SHOWPLAN_ALL` are the
    // ones with such a pair.
    #[test]
    fn a_repeat_mark_stands_only_for_the_second_of_two_letters() {
        const SPELLED: &[&str] = &[
            "AUTOPILOT",
            "CLASSIFICATION",
            "CONVERSATION",
            "COUNTER",
            "DEADLOCK_PRIORITY",
            "DIALOG",
            "DISABLE",
            "ENABLE",
            "GET",
            "HOLDLOCK",
            "ISOLATION",
            "LEVEL",
            "LOCK_TIMEOUT",
            "LOW",
            "MASTER",
            "MERGE",
            "MOVE",
            "NEXT",
            "NOEXEC",
            "NOLOCK",
            "READUNCOMMITTED",
            "RECEIVE",
            "REPEATABLE",
            "REPEATABLEREAD",
            "SEND",
            "SENSITIVITY",
            "SERIALIZABLE",
            "SHOWPLAN_ALL",
            "SHOWPLAN_TEXT",
            "SHOWPLAN_XML",
            "SIGNATURE",
            "SNAPSHOT",
            "SYMMETRIC",
            "TABLOCKX",
            "UNCOMMITTED",
            "UPDLOCK",
            "USING",
            "VALUE",
            "XACT_ABORT",
            "XLOCK",
        ];
        let mut doubled = Vec::new();
        for word in SPELLED {
            for at in 0..word.len() {
                let is_second = at > 0 && word.as_bytes()[at] == word.as_bytes()[at - 1];
                if is_second && !doubled.contains(word) {
                    doubled.push(*word);
                }
                for mark in REPEAT_MARKS {
                    let spelled = format!("{}{mark}{}", &word[..at], &word[at + 1..]);
                    assert_eq!(spells(&spelled, word), is_second, "{spelled:?}");
                }
            }
        }
        assert_eq!(
            doubled,
            [
                "CLASSIFICATION",
                "READUNCOMMITTED",
                "SHOWPLAN_ALL",
                "SYMMETRIC",
                "UNCOMMITTED"
            ]
        );
        // What `mode_letters` and an argument check read a mark as nothing in, none with such a pair.
        for name in ["DETAILED", "SAMPLED", "@UPDATEUSAGE", "@CONFIGVALUE"] {
            let pair = name.as_bytes().windows(2).any(|p| p[0] == p[1]);
            assert!(!pair, "{name}");
        }

        for mark in REPEAT_MARKS {
            assert!(!ignored_in_a_word(mark), "{mark:?}");
            assert_eq!(stands_for(mark), None, "{mark:?}");
            // Each was parsed on both servers: the mark goes by the letter before it, past what
            // they ignore on either side, in any case, and after a small capital.
            for (name, keyword) in [
                (format!("uncom{mark}it{mark}ed"), "UNCOMMITTED"),
                (format!("SYM\u{200D}{mark}ETRIC"), "SYMMETRIC"),
                (format!("SYM{mark}\u{200D}ETRIC"), "SYMMETRIC"),
                (format!("SYM\u{218}{mark}ETRIC"), "SYMMETRIC"),
                (format!("SYM{mark}\u{218}ETRIC"), "SYMMETRIC"),
                (format!("SHOWPLAN_AL\u{200D}{mark}"), "SHOWPLAN_ALL"),
                (format!("SHOWPLAN_AL\u{218}{mark}\u{200D}"), "SHOWPLAN_ALL"),
                (format!("SHOWPLAN_A\u{29F}{mark}"), "SHOWPLAN_ALL"),
                (format!("SHOWPLAN_A\u{200D}L{mark}"), "SHOWPLAN_ALL"),
                (format!("S\u{29C}OWPLAN_AL{mark}"), "SHOWPLAN_ALL"),
                (
                    format!("READUNCOM\u{200D}{mark}IT{mark}\u{200D}ED"),
                    "READUNCOMMITTED",
                ),
                (format!("CLAS\u{200D}{mark}IFICATION"), "CLASSIFICATION"),
            ] {
                assert!(spells(&name, keyword), "{name:?}");
            }
            // Each was those servers' error: first in a word, one letter too many, or a letter too
            // many after a ligature.
            for (name, keyword) in [
                (format!("{mark}NOEXEC"), "NOEXEC"),
                (format!("\u{200D}{mark}NOEXEC"), "NOEXEC"),
                (format!("NOEXEC{mark}"), "NOEXEC"),
                (format!("NO{mark}EXEC"), "NOEXEC"),
                (format!("SHOWPLAN_ALL{mark}"), "SHOWPLAN_ALL"),
                (format!("SHOWPLAN_AL{mark}{mark}"), "SHOWPLAN_ALL"),
                (format!("SHOWPLAN_AL{mark}L"), "SHOWPLAN_ALL"),
                (format!("SYM{mark}{mark}ETRIC"), "SYMMETRIC"),
                (format!("SY{mark}METRIC"), "SYMMETRIC"),
                (format!("CLA\u{DF}{mark}IFICATION"), "CLASSIFICATION"),
                (format!("MA\u{FB06}{mark}ER"), "MASTER"),
            ] {
                assert!(!spells(&name, keyword), "{name:?}");
            }

            let mut buf = [0; KEYWORD_MAX];
            assert_eq!(
                keyword(&format!("readuncom{mark}itted"), &mut buf),
                "READUNCOMMITTED"
            );
            // An ignored character between them doesn't lose the letter the mark repeats.
            assert_eq!(
                keyword(&format!("readuncom\u{200D}{mark}itted"), &mut buf),
                "READUNCOMMITTED"
            );
            // One letter past the buffer, from a mark too.
            assert_eq!(
                keyword(&format!("a{}", mark.to_string().repeat(16)), &mut buf),
                ""
            );
            assert_eq!(keyword(&format!("{mark}send"), &mut buf), "");
            // The first of two, or a word that has no such letter.
            assert_eq!(keyword(&format!("Del{mark}ete"), &mut buf), "");
            assert_eq!(keyword(&format!("COM{mark}IT"), &mut buf), "");
        }
    }

    #[test]
    fn a_repeat_mark_is_seen_by_each_rule_that_goes_by_the_comparison() {
        let mcp = Policy {
            reused_session: true,
            ..READ_ONLY
        };
        let nolock = UncommittedReads {
            nolock: true,
            ..UncommittedReads::default()
        };
        let hint = UncommittedReads {
            readuncommitted: true,
            ..UncommittedReads::default()
        };
        let level = UncommittedReads {
            isolation: true,
            ..UncommittedReads::default()
        };
        for mark in REPEAT_MARKS {
            // SQL Server 2025 reached this statement, and error 16108 said so.
            let sql = format!(
                "SELECT 1 a; ADD SENSITIVITY CLAS{mark}IFICATION TO t.c WITH (LABEL = 'a')"
            );
            assert_eq!(
                blocked(&sql).reason,
                "ADD SENSITIVITY CLASSIFICATION would write",
                "{sql:?}"
            );

            let sql = format!("OPEN SYM{mark}ETRIC KEY k DECRYPTION BY PASSWORD = 'x'");
            allowed(&sql);
            let refused = check(&sql, mcp).expect_err(&sql);
            assert!(refused.reason.starts_with("OPEN SYMMETRIC KEY"), "{sql:?}");

            for (sql, expected) in [
                (
                    format!("SET TRANSACTION ISOLATION LEVEL READ UNCOM{mark}ITTED"),
                    level,
                ),
                (
                    format!("SET TRANSACTION ISOLATION LEVEL READ UNCOMMIT{mark}ED"),
                    level,
                ),
                (
                    format!("SET TRAN ISOLATION LEVEL READ UNCOM{mark}IT{mark}ED"),
                    level,
                ),
                (
                    format!("SELECT 1 FROM sys.objects WITH (READUNCOM{mark}ITTED)"),
                    hint,
                ),
                (
                    format!("SELECT 1 FROM sys.objects WITH (READUNCOMMIT{mark}ED)"),
                    hint,
                ),
                (
                    format!("SELECT 1 FROM sys.objects (READUNCOM{mark}ITTED)"),
                    hint,
                ),
                (
                    format!("SELECT 1 FROM sys.objects ([READUNCOM{mark}ITTED])"),
                    hint,
                ),
                (
                    format!("SELECT 1 FROM sys.objects ([READUNCOMMIT{mark}ED])"),
                    hint,
                ),
                // A hint after NOLOCK, with spaces, goes by the comparison like NOLOCK itself.
                (
                    format!("SELECT 1 FROM sys.objects WITH (NOLOCK FORCESE{mark}K)"),
                    nolock,
                ),
                (
                    format!("SELECT 1 FROM sys.objects WITH (NOLOCK KE{mark}PIDENTITY)"),
                    nolock,
                ),
            ] {
                assert_eq!(uncommitted_reads(&sql), expected, "{sql:?}");
            }

            for sql in [
                format!("SET SHOWPLAN_AL{mark} ON"),
                format!("SET SHOWPLAN_A\u{29F}{mark} ON"),
                format!("SET SHOW\u{200D}PLAN_AL{mark} ON"),
                format!("SET S\u{29C}OWPLAN_AL{mark} ON"),
            ] {
                assert!(sets_output_modes(&sql), "{sql:?}");
                assert!(several_outputs(&sql), "{sql:?}");
            }

            // The whole word has to spell the keyword, so these stay names and reads.
            allowed(&format!("SELECT 1 AS CLAS{mark}IFICATION"));
            allowed(&format!("SELECT 1 AS SYM{mark}ETRIC"));
            allowed(&format!("SELECT 1 AS UNCOM{mark}ITTED"));
            allowed(&format!("ALTER TABLE #t ADD SENSITIVITY{mark} int"));
            let sql = format!("OPEN SYM{mark}ETRIC");
            assert_eq!(check(&sql, mcp), Ok(()), "a cursor: {sql:?}");
            assert_eq!(
                uncommitted_reads(&format!("SELECT READUNCOM{mark}ITTED FROM t")),
                UncommittedReads::default()
            );
        }
        // Real words that hold one.
        allowed("SELECT \u{30B3}\u{30FC}\u{30D2}\u{30FC} FROM t");
        allowed("SELECT \u{643}\u{651}\u{62A}\u{627}\u{628} AS a FROM t");
    }

    // A hint after NOLOCK isn't reserved either: `FORCESEEK<joiner>` parsed on both servers.
    #[test]
    fn a_hint_after_nolock_goes_by_the_comparison() {
        let nolock = UncommittedReads {
            nolock: true,
            ..UncommittedReads::default()
        };
        for sql in [
            "SELECT 1 FROM sys.objects WITH (NOLOCK FORCESEEK)",
            "SELECT 1 FROM sys.objects WITH (NOLOCK FORCESEEK\u{200D})",
            "SELECT 1 FROM sys.objects WITH (NOLOCK FORCESEEK\u{218})",
        ] {
            assert_eq!(uncommitted_reads(sql), nolock, "{sql:?}");
        }
        // A column of `OPENJSON` is followed by its type, however that is written.
        for sql in [
            "SELECT 1 FROM OPENJSON('[]') WITH (nolock int)",
            "SELECT 1 FROM OPENJSON('[]') WITH (nolock nvarchar\u{200D})",
        ] {
            assert_eq!(
                uncommitted_reads(sql),
                UncommittedReads::default(),
                "{sql:?}"
            );
        }
    }

    // The mode's parameter is nvarchar(20), in UTF-16 units: neither bytes of UTF-8 nor characters.
    // Each `blocked` here scanned on both servers, on a call scoped to a table of its own.
    #[test]
    fn the_mode_is_cut_at_twenty_utf16_units() {
        const SMILE: &str = "\u{1F600}";
        for (text, units, kept) in [
            ("abc", 2, "ab"),
            ("abc", 3, "abc"),
            ("abc", 4, "abc"),
            ("", 0, ""),
            ("\u{200D}a", 1, "\u{200D}"),
            ("\u{200D}a", 2, "\u{200D}a"),
            // A pair doesn't fit in one unit, and isn't split.
            ("a\u{1F600}b", 1, "a"),
            ("a\u{1F600}b", 2, "a"),
            ("a\u{1F600}b", 3, "a\u{1F600}"),
            ("a\u{1F600}b", 4, "a\u{1F600}b"),
        ] {
            assert_eq!(cut_to_units(text, units), kept, "{text:?} at {units}");
        }
        let call = |mode: &str| {
            format!("SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,{mode})")
        };
        for mode in [
            // 14 and 20 units, 26 and 44 bytes: a cut at 20 bytes would leave `DE`.
            format!("N'DE{}TAILED'", "\u{200D}".repeat(6)),
            format!("N'DE{}TAILED'", "\u{200D}".repeat(12)),
            // 22 units, the last two of which are cut, in 16 characters.
            format!("N'DETAILED{}zz'", SMILE.repeat(6)),
        ] {
            let sql = call(&mode);
            let b = blocked(&sql);
            assert!(b.reason.contains("'DETAILED'"), "{mode:?}: {}", b.reason);
        }
        // 21 units: the `D` goes, which is the servers' error 2561, so nothing would scan.
        allowed(&call(&format!("N'DE{}TAILED'", "\u{200D}".repeat(13))));
    }

    #[test]
    fn spelling_goes_by_the_fold() {
        for (name, keyword, expected) in [
            ("NOEXEC", "NOEXEC", true),
            ("noexec", "NOEXEC", true),
            ("NOEXEC  ", "NOEXEC", true),
            ("NOEXEC\u{200D}", "NOEXEC", true),
            ("\u{FEFF}NO\u{200D}EXEC\u{200C} ", "NOEXEC", true),
            ("NOEXEC\u{218}", "NOEXEC", true),
            ("\u{274}OEXEC", "NOEXEC", true),
            ("n\u{153}xec", "NOEXEC", true),
            ("N\u{152}XEC", "NOEXEC", true),
            ("MA\u{FB06}ER", "MASTER", true),
            ("\u{FF2E}\u{FF4F}EXEC", "NOEXEC", false),
            ("\u{207F}OEXEC", "NOEXEC", false),
            ("NOEXEC\u{301}", "NOEXEC", false),
            ("NOEXE", "NOEXEC", false),
            ("NOEXECS", "NOEXEC", false),
            ("N\u{153}", "NOEXEC", false),
            ("NOEXEC\u{00E9}", "NOEXEC", false),
            ("\u{65F6}NOEXEC", "NOEXEC", false),
            ("NOEXEC\u{1F600}", "NOEXEC", false),
            ("", "NOEXEC", false),
            ("\u{200D}", "NOEXEC", false),
        ] {
            assert_eq!(spells(name, keyword), expected, "{name:?}");
        }
        for (name, object, expected) in [
            ("sys", "SYS", true),
            ("[sys", "SYS", false),
            ("sys ", "SYS", true),
            ("\u{FF53}\u{FF59}\u{FF53}", "SYS", true),
            ("s\u{28F}s", "SYS", true),
            ("sys\u{00E9}", "SYS", true),
            ("sys\u{00E9} ", "SYS", true),
            ("sys\u{301}", "SYS", true),
            ("s\u{FD}s", "SYS", true),
            ("sy", "SYS", false),
            ("sysx", "SYS", false),
            ("dm_db_i\u{207F}dex", "DM_DB_INDEX", true),
        ] {
            assert_eq!(names(name, object), expected, "{name:?}");
        }
        let mut buf = [0; KEYWORD_MAX];
        assert_eq!(keyword("delete", &mut buf), "DELETE");
        assert_eq!(keyword("DELETE\u{65F6}", &mut buf), "");
        assert_eq!(keyword("OPENDATASOURCEXYZ", &mut buf), "");
        assert_eq!(keyword(&"a\u{200D}".repeat(17), &mut buf), "");
        // The words the servers compare by collation go by it, and only those.
        assert_eq!(keyword("sen\u{200D}d", &mut buf), "SEND");
        assert_eq!(keyword("SE\u{274}D", &mut buf), "SEND");
        assert_eq!(keyword("DISABLE\u{218}", &mut buf), "DISABLE");
        assert_eq!(keyword("\u{FF53}end", &mut buf), "");
        assert_eq!(keyword("sen\u{301}d", &mut buf), "");
        assert_eq!(keyword("del\u{200D}ete", &mut buf), "");
        assert_eq!(keyword("\u{FF44}elete", &mut buf), "");
        assert_eq!(keyword("distinct\u{200D}", &mut buf), "");
        assert_eq!(keyword("join\u{200D}", &mut buf), "");
        // A character that would cut to an ASCII letter is no such letter: U+0144 ends in 0x44.
        assert_eq!(keyword("\u{144}ELETE", &mut buf), "");
        assert_eq!(keyword("\u{144}ISABLE", &mut buf), "");
        // A letter that stands for two can't run past the buffer.
        assert_eq!(keyword(&"\u{153}".repeat(9), &mut buf), "");
    }

    // sp_spaceused's and sp_configure's parameters are found by collation too, and there sqlh does
    // refuse: `@updateusage` with a joiner in it got the parameter's own error 15143 from the
    // server. Neither procedure has a parameter whose name needs a character beyond ASCII.
    #[test]
    fn an_argument_check_reads_through_what_a_collation_ignores() {
        for (sql, advice) in [
            (
                "EXEC sp_spaceused @objname = 'a', @updateusage\u{200D} = 'true'",
                "Leave @updateusage out",
            ),
            (
                "EXEC sp_spaceused @\u{FF55}pdateusage = 'true'",
                "Leave @updateusage out",
            ),
            (
                "EXEC sp_spaceused @updateusage\u{FEFF}='true'",
                "Leave @updateusage out",
            ),
            (
                "EXEC sp_configure 'a', @configvalue\u{200D} = 1",
                "Read sys.configurations",
            ),
            (
                "sp_configure @configname = 'a', @\u{FF43}onfigvalue = 1",
                "Read sys.configurations",
            ),
        ] {
            let b = blocked(sql);
            assert!(b.advice.starts_with(advice), "{sql:?}: {}", b.advice);
        }
        allowed("EXEC sp_spaceused @objname = N'é'");
        allowed("EXEC sp_configure @configname = N'é'");
    }

    #[test]
    fn under_check_the_advice_does_not_promise_a_run() {
        let compile_only = Policy {
            writes: false,
            compile_only: true,
            reused_session: false,
            lock_timeout: 10,
            snapshot: false,
        };
        for (sql, advice) in [
            (
                "EXEC sp_WhoIsActive",
                "Rerun with --allow-write to compile it as written",
            ),
            (
                "DBCC FREEPROCCACHE",
                "Rerun with --allow-write to compile it as written",
            ),
            (
                "sp_WhoIsActive",
                "Fix it if it's a typo, or rerun with --allow-write to compile it as written",
            ),
            (
                "EXEC dbo.sp_who",
                "Call it as sys.sp_who, or rerun with --allow-write to compile it as written",
            ),
            // These never said it would run.
            (
                "DBCC LOGINFO",
                "Read sys.dm_db_log_info instead, or rerun with --allow-write",
            ),
            ("DELETE dbo.T", WRITE_ADVICE),
        ] {
            let b = check(sql, compile_only).expect_err(sql);
            assert_eq!(b.advice, advice, "{sql}");
            // Where the flag doesn't work, none of this shows.
            let off = b.advice_for(Some(&WritesOff::Mcp));
            assert!(!off.contains("--allow-write"), "{sql}: {off}");
        }
        assert_eq!(
            blocked("EXEC sp_WhoIsActive").advice,
            "Rerun with --allow-write to run it as written"
        );
    }

    #[test]
    fn a_from_inside_an_expression_opens_no_table_list() {
        let none = UncommittedReads::default();
        let nolock = UncommittedReads {
            nolock: true,
            ..none
        };
        for (sql, expected) in [
            ("SELECT TRIM(CHAR(32) FROM UPPER(nolock)) FROM #t", none),
            ("SELECT trim(N' ' FROM LTRIM(readuncommitted)) FROM t", none),
            (
                "SELECT TRIM(TRIM(a FROM b) FROM UPPER(nolock)) FROM t",
                none,
            ),
            (
                "SELECT TRIM(a FROM TRIM(b FROM UPPER(nolock))) FROM t",
                none,
            ),
            ("SELECT TRIM(LEADING a FROM UPPER(nolock)) FROM t", none),
            ("SELECT 1 FROM t WHERE a IS DISTINCT FROM ABS(nolock)", none),
            (
                "SELECT 1 FROM t WHERE a IS NOT DISTINCT FROM ABS(nolock)",
                none,
            ),
            // The real ones next to them still count.
            ("SELECT TRIM(a FROM b) FROM t (NOLOCK)", nolock),
            ("SELECT TRIM(a FROM b) FROM t WITH (NOLOCK)", nolock),
            (
                "SELECT TRIM((SELECT TOP 1 c FROM u (NOLOCK)) FROM b) FROM t",
                nolock,
            ),
            (
                "SELECT TRIM(a FROM (SELECT TOP 1 c FROM u (NOLOCK))) FROM t",
                nolock,
            ),
            ("SELECT DISTINCT a FROM t (NOLOCK)", nolock),
            // A `(` at the depth of an earlier `TRIM(` is another parenthesis.
            (
                "SELECT TRIM(a FROM b), (SELECT 1 FROM u (NOLOCK)) FROM t",
                nolock,
            ),
        ] {
            assert_eq!(uncommitted_reads(sql), expected, "{sql}");
        }
    }

    // The spellings of decision 30(a)'s hints that DESIGN.md §4.3 didn't list as limits. The
    // servers ran each, and `#t ([NOLOCKX])` is their error 207, so these are taken as hints.
    #[test]
    fn hints_are_found_in_every_spelling_the_lexer_can_see() {
        let none = UncommittedReads::default();
        let nolock = UncommittedReads {
            nolock: true,
            ..none
        };
        let hint = UncommittedReads {
            readuncommitted: true,
            ..none
        };
        let level = UncommittedReads {
            isolation: true,
            ..none
        };
        for (sql, expected) in [
            ("SELECT * FROM sys.objects ([NOLOCK ]) WHERE 1 = 0", nolock),
            ("SELECT * FROM #t ([NOLOCK  ])", nolock),
            ("SELECT * FROM #t (\"READUNCOMMITTED \")", hint),
            ("SELECT * FROM tempdb..#t (NOLOCK)", nolock),
            ("SELECT * FROM tempdb.dbo.#t x (NOLOCK)", nolock),
            ("SELECT * FROM dbo.#t (READUNCOMMITTED)", hint),
            ("SELECT 1 FROM #t (NOLOCK\u{A0})", nolock),
            ("SELECT 1 FROM #t\u{B}WITH(\u{B}NOLOCK\u{B})", nolock),
            ("SELECT 1 FROM #t (\u{B}NOLOCK)", nolock),
            ("SELECT 1 --x\rFROM #t (NOLOCK)", nolock),
            ("SELECT 1FROM #t (NOLOCK)", nolock),
            (
                "SET\u{A0}TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
                level,
            ),
            (
                "SET TRANSACTION ISOLATION LEVEL READ\u{3000}UNCOMMITTED",
                level,
            ),
            ("SELECT * FROM #t (NOLOCK\u{200D})", nolock),
            ("SELECT * FROM #t ([NOLOCK\u{200D}])", nolock),
            ("SELECT * FROM #t WITH (NOLOCK\u{200D})", nolock),
            (
                "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED\u{200D}",
                level,
            ),
            // Not a hint: a name of its own (error 207).
            ("SELECT * FROM #t ([NOLOCKX])", none),
            // What the servers ignore in a hint's name or the words of the level, and the letters
            // they read as others'. The parse takes each.
            ("SELECT 1 FROM sys.objects WITH (NOLOCK\u{218})", nolock),
            ("SELECT 1 FROM sys.objects (NOLOCK\u{218})", nolock),
            ("SELECT 1 FROM sys.objects o (\u{274}OLOCK)", nolock),
            ("SELECT 1 FROM sys.objects WITH (\u{274}OLOCK)", nolock),
            (
                "SELECT 1 FROM sys.objects WITH (READ\u{218}UNCOMMITTED)",
                hint,
            ),
            (
                "SET TRANSACTION \u{26A}SOLATION LEVEL READ UNCOMMITTED",
                level,
            ),
            (
                "SET TRANSACTION ISOLATION\u{200D} LEVEL READ UNCOMMITTED",
                level,
            ),
            (
                "SET TRANSACTION ISOLATION LE\u{200D}VEL READ UNCOMMITTED",
                level,
            ),
            (
                "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED\u{218}",
                level,
            ),
            // `READ` is exact on the servers: their error 102.
            (
                "SET TRANSACTION ISOLATION LEVEL READ\u{200D} UNCOMMITTED",
                none,
            ),
            // An alias spelled like a temp table can take the hint, and a name a leading dot.
            ("SELECT 1 a FROM sys.objects #a (NOLOCK)", nolock),
            ("SELECT 1 a FROM sys.objects AS #a (NOLOCK)", nolock),
            ("SELECT 1 a FROM .sys.objects (NOLOCK)", nolock),
            ("SELECT 1 a FROM ..t (NOLOCK)", nolock),
            ("SELECT 1 a FROM t WITH (NOLOCK) #a, u (NOLOCK)", nolock),
            // Reserved words the servers compare exactly, so these are aliases: what would turn
            // the note off goes by the exact spelling.
            (
                "SELECT 1 AS DISTINCT\u{200D} FROM sys.objects (NOLOCK)",
                nolock,
            ),
            (
                "SELECT 1 AS DISTINCT\u{301} FROM sys.objects (NOLOCK)",
                nolock,
            ),
            (
                "SELECT 1 AS \u{FF24}ISTINCT FROM sys.objects (NOLOCK)",
                nolock,
            ),
            (
                "SELECT 1 AS DISTINCT\u{218} FROM sys.objects (NOLOCK)",
                nolock,
            ),
            ("SELECT 1 x FROM sys.objects JOIN\u{200D} (NOLOCK)", nolock),
            ("SELECT 1 x FROM sys.objects USING\u{200D} (NOLOCK)", nolock),
            ("SELECT 1 x FROM sys.objects FROM\u{200D} (NOLOCK)", nolock),
            ("SELECT 1 x FROM sys.objects WITH\u{200D} (NOLOCK)", nolock),
        ] {
            assert_eq!(uncommitted_reads(sql), expected, "{sql:?}");
        }
    }

    // DESIGN.md §4.3's limit, both ways. The scan tracks a `TRIM(` to depth 63, and from 64 reads
    // its `FROM` as a table list, which says too much but never hides a later `FROM`.
    #[test]
    fn a_trim_past_the_depth_it_is_tracked_to_says_too_much_and_hides_nothing() {
        let none = UncommittedReads::default();
        let nolock = UncommittedReads {
            nolock: true,
            ..none
        };
        let nested = |outer: usize, inner: &str| {
            format!("SELECT {}{inner}{}", "(".repeat(outer), ")".repeat(outer))
        };
        let trim = "TRIM(x FROM f(nolock))";
        assert_eq!(uncommitted_reads(&nested(61, trim)), none);
        assert_eq!(uncommitted_reads(&nested(62, trim)), none);
        assert_eq!(uncommitted_reads(&nested(63, trim)), nolock);
        assert_eq!(uncommitted_reads(&nested(70, trim)), nolock);
        for outer in [1, 62, 63, 64, 70] {
            let sql = format!("{} FROM t (NOLOCK)", nested(outer, "TRIM(a FROM b)"));
            assert_eq!(uncommitted_reads(&sql), nolock, "{outer}");
            let sql = nested(outer, "SELECT TOP 1 c FROM t (NOLOCK)");
            assert_eq!(uncommitted_reads(&sql), nolock, "{outer}");
        }
    }

    const FOR_WRITING: &str = "Remove it: a read without it releases its locks as it goes";
    const FOR_ONE_VIEW: &str = "Remove it; if the run needs one consistent view, add --snapshot, in \
                                place of any --read-uncommitted";

    /// The reason a lock hint is refused with, `written` being how the text spells it.
    fn holds(hint: &str, written: &str) -> String {
        format!(
            "{hint} holds its locks until the run ends, so other sessions wait on them (if it is \
             a column name, write it as [{written}], or t.[{written}] in parentheses; where a \
             column list defines it, use another name)"
        )
    }

    // Decision 24 (command-categories.md §6.4). Each spelling left these locks held after its
    // statement on SQL Server 2016 SP3 and 2025, but for `HOLDLOCK<U+200D>`, which 2016 refuses.
    #[test]
    fn lock_holding_hints_are_refused_wherever_they_stand() {
        for (hint, advice) in [
            ("UPDLOCK", FOR_WRITING),
            ("XLOCK", FOR_WRITING),
            ("TABLOCKX", FOR_WRITING),
            ("HOLDLOCK", FOR_ONE_VIEW),
            ("SERIALIZABLE", FOR_ONE_VIEW),
            ("REPEATABLEREAD", FOR_ONE_VIEW),
        ] {
            for written in [
                hint.to_owned(),
                hint.to_lowercase(),
                format!("{hint}\u{200D}"),
            ] {
                for sql in [
                    format!("SELECT *\nFROM t WITH ({written})"),
                    format!("SELECT *\nFROM t a WITH (ROWLOCK, {written})"),
                    format!("SELECT *\nFROM t ({written})"),
                    format!("SELECT *\nFROM t a ({written})"),
                    format!("INSERT INTO #t SELECT a\nFROM t WITH ({written})"),
                    format!("MERGE INTO #t\nWITH ({written}) AS d USING t ON 1 = 1"),
                    // A name, which the reason says how to write.
                    format!("SELECT 1\nAS {written}"),
                ] {
                    let b = blocked(&sql);
                    assert_eq!(b.line, 2, "{sql:?}");
                    assert_eq!(b.reason, holds(hint, &written), "{sql:?}");
                    assert_eq!(b.advice, advice, "{sql:?}");
                    assert!(!b.lifted_by_write);
                }
            }
            // Quoted, it is the hint only alone in the parentheses after a table's name, and any
            // name could be a table's.
            for quoted in [
                format!("[{hint}]"),
                format!("[{hint} ]"),
                format!("\"{hint}\""),
                format!("[{hint}\u{200D}]"),
                format!("[\u{200D}{hint}]"),
                format!("[\u{218}{hint}]"),
            ] {
                for sql in [
                    format!("SELECT * FROM t ({quoted})"),
                    format!("SELECT * FROM t (({quoted}))"),
                    format!("SELECT * FROM [t]({quoted})"),
                    format!("SELECT * FROM #t ({quoted})"),
                    format!("SELECT * FROM (SELECT 1 AS x) AS d, dbo.t ({quoted})"),
                    format!("SELECT * FROM (VALUES (1)) AS v(x), t ({quoted})"),
                    format!("SELECT * FROM a JOIN b ON a.x = b.x, t ({quoted})"),
                    format!("SELECT * FROM a CROSS APPLY t ({quoted})"),
                    // Words the guard's lists hold and T-SQL doesn't reserve.
                    format!("SELECT * FROM GET ({quoted})"),
                    format!("SELECT * FROM dbo.move ({quoted})"),
                    format!("SELECT * FROM Output ({quoted})"),
                    format!("SELECT * FROM THROW ({quoted})"),
                    // A function's argument or a column list, which reads the same.
                    format!("SELECT * FROM a CROSS APPLY f({quoted})"),
                    format!("INSERT INTO #t ({quoted}) SELECT 1"),
                    format!("SELECT * FROM a, dbo.t ({quoted})"),
                    format!("SELECT * FROM a JOIN dbo.t ({quoted}) ON 1 = 1"),
                    format!("SELECT * FROM (t ({quoted}) JOIN b ON 1 = 1)"),
                ] {
                    let b = blocked(&sql);
                    assert_eq!(
                        b.reason,
                        format!(
                            "{hint} holds its locks until the run ends, so other sessions wait \
                             on them (if it is a column name, write it as t.{}; where a column \
                             list defines it, use another name)",
                            shown(&quoted)
                        ),
                        "{sql:?}"
                    );
                    assert_eq!(b.advice, advice, "{sql:?}");
                }
                for sql in [
                    format!("SELECT {quoted} FROM t WHERE ({quoted}) = 1"),
                    format!("SELECT a, MAX(t.{quoted}) FROM t GROUP BY a, ({quoted})"),
                    format!("SELECT a FROM t WHERE 1 IN ({quoted})"),
                    format!("SELECT dbo.f(1, {quoted}), dbo.f(1, ({quoted})) FROM t"),
                    format!("INSERT INTO #t (#t.{quoted}) SELECT 1"),
                    format!("SELECT 1 AS {quoted}"),
                    format!("SELECT * FROM {quoted}"),
                ] {
                    allowed(&sql);
                }
            }
            allowed(&format!("SELECT '{hint}' -- {hint}\n/* {hint} */"));
        }
        // The first that is a hint, past one that isn't, and on its own line.
        let b = blocked("SELECT MAX(t.[XLOCK])\nFROM t ([UPDLOCK])");
        assert_eq!(b.line, 2);
        assert!(b.reason.starts_with("UPDLOCK holds"), "{}", b.reason);
        // These let their locks go with the statement, or take none.
        for sql in [
            "SELECT * FROM t WITH (TABLOCK)",
            "SELECT * FROM t WITH (READPAST, ROWLOCK)",
            "SELECT * FROM t WITH (NOLOCK)",
            "SELECT * FROM t WITH (PAGLOCK, NOWAIT, READCOMMITTEDLOCK)",
            "SELECT * FROM t WITH (SNAPSHOT)",
            "INSERT INTO #t WITH (TABLOCK) SELECT a FROM t",
            "SELECT snapshot, repeatable FROM t",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn isolation_levels_that_hold_locks_are_refused_and_snapshot_is_the_runs() {
        const SET: &str = "SET TRANSACTION ISOLATION LEVEL";
        let snapshot_run = Policy {
            snapshot: true,
            ..READ_ONLY
        };
        for (sql, level) in [
            (
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "SERIALIZABLE",
            ),
            (
                "set tran isolation level serializable; SELECT 1",
                "SERIALIZABLE",
            ),
            (
                "SET TRAN ISOLATION LEVEL SERIALIZABLE\u{200D}",
                "SERIALIZABLE",
            ),
            (
                "SET TRAN ISOLATION\u{200D} LEVEL\u{200D} SERIALIZABLE",
                "SERIALIZABLE",
            ),
            (
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
                "REPEATABLE READ",
            ),
            (
                "SET TRAN ISOLATION LEVEL REPEATABLE\u{200D} /* a */ read",
                "REPEATABLE READ",
            ),
        ] {
            let b = blocked(sql);
            let reason = format!(
                "{SET} {level} holds its locks until the run ends, so other sessions wait on them"
            );
            assert_eq!(b.reason, reason, "{sql:?}");
            assert_eq!(b.advice, FOR_ONE_VIEW, "{sql:?}");
            assert_eq!(
                b.advice_for(Some(&WritesOff::Mcp)),
                "Remove it (snapshot = true in the profile, in place of any read_uncommitted, gives \
                 one consistent view)"
            );
            // Under SNAPSHOT already, there is no flag to add.
            let b = check(sql, snapshot_run).expect_err("refused");
            assert_eq!((b.reason, b.advice), (reason, FOR_WRITING.to_owned()));
        }
        for sql in [
            "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
            "SET TRAN ISOLATION LEVEL snapshot\u{200D}",
        ] {
            let b = blocked(sql);
            assert_eq!(
                b.reason,
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT can't work inside the run's read-only \
                 transaction, which has already begun (error 3951)"
            );
            let advice = "Rerun with --snapshot, in place of any --read-uncommitted: it sets the \
                          level before the transaction begins";
            assert_eq!(b.advice, advice);
            assert_eq!(b.advice_for(Some(&WritesOff::Profile("p".into()))), advice);
            assert_eq!(
                b.advice_for(Some(&WritesOff::Mcp)),
                "Remove it: a call can't set it, only the profile (snapshot = true, in place of \
                 any read_uncommitted)"
            );
            // The rerun the advice asks for takes the same SQL.
            assert_eq!(check(sql, snapshot_run), Ok(()));
        }
        for sql in [
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
        ] {
            allowed(sql);
            assert_eq!(check(sql, snapshot_run), Ok(()));
        }
    }

    #[test]
    fn a_deadlock_priority_above_low_is_refused() {
        // Each kept the session at -5 or below on both servers.
        for value in [
            "LOW",
            "low",
            "LOW\u{200D}",
            "-5",
            "-10",
            "- 5",
            "-/* a */7",
            "-05",
        ] {
            allowed(&format!("SET DEADLOCK_PRIORITY {value}; SELECT 1"));
        }
        const RAISES: &str = "can make another session the deadlock victim instead of this one";
        const UNREAD: &str = "isn't a value sqlh can check";
        for (value, shown, why) in [
            ("NORMAL", "NORMAL", RAISES),
            ("HIGH", "HIGH", RAISES),
            ("-4", "-4", RAISES),
            ("- 4", "-4", RAISES),
            ("0", "0", RAISES),
            ("10", "10", RAISES),
            ("@p", "@p", UNREAD),
            ("'HIGH'", "'HIGH'", UNREAD),
            ("N'HIGH'", "N'HIGH'", UNREAD),
            ("[HIGH]", "[HIGH]", UNREAD),
            // Past -10 is the servers' error; LOW quoted is LOW, but the rule asks for the word.
            ("-11", "-11", RAISES),
            ("'LOW'", "'LOW'", UNREAD),
        ] {
            for option in [
                "DEADLOCK_PRIORITY",
                "deadlock_priority",
                "DEADLOCK\u{200D}_PRIORITY",
            ] {
                let b = blocked(&format!("SELECT 1\nSET {option} {value}"));
                assert_eq!(b.line, 2);
                assert_eq!(b.reason, format!("SET DEADLOCK_PRIORITY {shown} {why}"));
                let advice =
                    "Remove it: the run is already at LOW, and only LOW or -10 to -5 may be set";
                assert_eq!(b.advice, advice);
                assert_eq!(b.advice_for(Some(&WritesOff::Mcp)), advice);
            }
        }
    }

    #[test]
    fn a_lock_timeout_is_allowed_up_to_the_runs_own() {
        let run = |seconds| Policy {
            lock_timeout: seconds,
            ..READ_ONLY
        };
        let set = |value: &str, seconds| {
            check(&format!("SET LOCK_TIMEOUT {value}"), run(seconds)).map_err(|b| {
                (
                    b.reason.clone(),
                    b.advice.clone(),
                    b.advice_for(Some(&WritesOff::Mcp)),
                )
            })
        };
        for (value, seconds) in [
            ("0", 10),
            ("10000", 10),
            ("007", 10),
            ("-0", 10),
            ("99SELECT 1", 10),
            ("3000", 3),
            ("30000", 30),
            ("2147483000", 2_147_483),
            // No lock timeout: 10 s is the most.
            ("10000", 0),
        ] {
            assert_eq!(set(value, seconds), Ok(()), "{value} in {seconds} s");
        }
        for (value, seconds, reason, advice, mcp) in [
            (
                "30000",
                10,
                "SET LOCK_TIMEOUT 30000 would wait longer than the run's lock timeout (10 s)",
                "Set 0 to 10000 (milliseconds), or rerun with --lock-timeout 30",
                "Set 0 to 10000 (milliseconds); only the profile's lock_timeout allows more",
            ),
            (
                "3001",
                3,
                "SET LOCK_TIMEOUT 3001 would wait longer than the run's lock timeout (3 s)",
                "Set 0 to 3000 (milliseconds), or rerun with --lock-timeout 4",
                "Set 0 to 3000 (milliseconds); only the profile's lock_timeout allows more",
            ),
            (
                "2147483647",
                10,
                "SET LOCK_TIMEOUT 2147483647 would wait longer than the run's lock timeout (10 s)",
                "Set 0 to 10000 (milliseconds), or rerun with --lock-timeout 0 and without it",
                "Set 0 to 10000 (milliseconds); only the profile's lock_timeout allows more",
            ),
            (
                "10001",
                0,
                "SET LOCK_TIMEOUT 10001 would wait longer than 10 s, the most the SQL may set \
                 when the run has no lock timeout",
                "Set 0 to 10000 (milliseconds), or rerun with --lock-timeout 11",
                "Set 0 to 10000 (milliseconds); only the profile's lock_timeout allows more",
            ),
            (
                "- /* a */ 1",
                10,
                "SET LOCK_TIMEOUT -1 would wait for a lock without limit",
                "Set 0 to 10000 (milliseconds), or rerun with --lock-timeout 0 and without it",
                "Set 0 to 10000 (milliseconds); only the profile's lock_timeout allows more",
            ),
            (
                "-1",
                0,
                "SET LOCK_TIMEOUT -1 would wait for a lock without limit",
                "Remove it: the run has no lock timeout already",
                "Set 0 to 10000 (milliseconds); only the profile's lock_timeout allows more",
            ),
            (
                "@t",
                10,
                "SET LOCK_TIMEOUT @t isn't a number sqlh can check",
                "Set 0 to 10000 (milliseconds)",
                "Set 0 to 10000 (milliseconds)",
            ),
        ] {
            assert_eq!(
                set(value, seconds),
                Err((reason.into(), advice.into(), mcp.into())),
                "{value} in {seconds} s"
            );
        }
        assert!(check("SET lock_timeout\u{200D} 99999", READ_ONLY).is_err());
    }

    // R117: both servers apply each option of a list (2016 SP3 and 2025), so each is checked; the
    // ones that pass are what they refuse whole (102, 156, 195), or a column's.
    #[test]
    fn a_contention_setting_is_found_anywhere_in_a_set_list() {
        for before in [
            "DEADLOCK_PRIORITY LOW",
            "DEADLOCK_PRIORITY - /* a */ 5",
            "LOCK_TIMEOUT 500",
            "DATEFIRST 1",
            "DATEFIRST @d",
            "DATEFORMAT mdy",
            "LANGUAGE us_english",
            "LANGUAGE N'us_english'",
            "LANGUAGE [us_english]",
            "CONTEXT_INFO 0x",
            "FIPS_FLAGGER 'ENTRY'",
            "QUERY_GOVERNOR_COST_LIMIT -1",
            "QUERY_GOVERNOR_COST_LIMIT 1.5",
            "QUERY_GOVERNOR_COST_LIMIT 1.",
            "QUERY_GOVERNOR_COST_LIMIT .5",
            "QUERY_GOVERNOR_COST_LIMIT - /* a */ .5",
            "CONTEXT_INFO .5e1",
            "CONTEXT_INFO $.5",
            "CONTEXT_INFO -\u{20AC}.5",
            "CONTEXT_INFO $-5",
            "CONTEXT_INFO {guid '6F9619FF-8B86-D011-B42D-00C04FC964FF'}",
            "CONTEXT_INFO { /* a */ GUID N'6F9619FF-8B86-D011-B42D-00C04FC964FF' }",
            "DATEFIRST 1, DATEFORMAT mdy, LANGUAGE us_english",
        ] {
            for (option, reason) in [
                ("LOCK_TIMEOUT 99999", "SET LOCK_TIMEOUT 99999 would"),
                ("lock_timeout\u{200D} -1", "SET LOCK_TIMEOUT -1 would"),
                ("DEADLOCK_PRIORITY HIGH", "SET DEADLOCK_PRIORITY HIGH can"),
                (
                    "DATEFIRST 3, DEADLOCK_PRIORITY 5",
                    "SET DEADLOCK_PRIORITY 5 can",
                ),
            ] {
                let sql = format!("SET {before}, {option} SELECT 1");
                assert!(blocked(&sql).reason.starts_with(reason), "{sql:?}");
            }
            allowed(&format!(
                "SET {before}, LOCK_TIMEOUT 500, DEADLOCK_PRIORITY -7 SELECT 1"
            ));
        }
        for sql in [
            "SET DATEFIRST 1 SELECT session_id, lock_timeout, deadlock_priority FROM dbo.T",
            "SET NOCOUNT ON SELECT session_id, lock_timeout FROM dbo.T",
            "UPDATE #t SET a = 1, lock_timeout = 99999",
            "UPDATE #t SET a.b = 1, lock_timeout = 99999",
            "UPDATE #t SET a -= .5, lock_timeout = 99999",
            "UPDATE #t SET a.modify('delete /x'), lock_timeout = 99999",
            "SET DATEFIRST 1, [LOCK_TIMEOUT] 99999",
        ] {
            allowed(sql);
        }
    }

    #[test]
    fn a_batch_of_set_lists_takes_linear_work() {
        let per_byte = |sql: String| {
            let work = Work::new(&sql, WORK_BASE, WORK_PER_BYTE);
            let guard = Guard {
                sql: &sql,
                work: &work,
                compile_only: false,
                reused_session: false,
                lock_timeout: 10,
                snapshot: false,
            };
            assert_eq!(guard.check_writes(), Ok(()));
            assert!(!work.exceeded());
            work.used.get() as f64 / sql.len() as f64
        };
        for list in [
            "DATEFIRST 1, ",
            "SET 1, ",
            "SET, ",
            "DATEFIRST SET, ",
            "a - . 1 1 + ",
            "SET a . ",
            "SET a { ",
            "a {b}, ",
        ] {
            let of = |n: usize| per_byte(format!("SET {}DATEFIRST 1", list.repeat(n)));
            let (small, large) = (of(100), of(10_000));
            assert!(large < small * 1.1, "{list:?}: {small} {large}");
        }
    }

    // What a refusal says to write instead is let through (R108, R110).
    #[test]
    fn what_a_lock_refusal_advises_passes() {
        for (sql, fixed) in [
            ("SELECT XLOCK FROM t", "SELECT [XLOCK] FROM t"),
            ("SELECT 1 AS XLOCK", "SELECT 1 AS [XLOCK]"),
            ("SELECT MAX(XLOCK) FROM t", "SELECT MAX(t.[XLOCK]) FROM t"),
            ("SELECT MAX([XLOCK]) FROM t", "SELECT MAX(t.[XLOCK]) FROM t"),
            (
                "WITH c([XLOCK]) AS (SELECT 1) SELECT * FROM c",
                "WITH c(x) AS (SELECT 1) SELECT x AS [XLOCK] FROM c",
            ),
            (
                "SELECT * FROM (VALUES (1)) AS v(XLOCK)",
                "SELECT * FROM (VALUES (1)) AS v(x)",
            ),
        ] {
            let b = blocked(sql);
            assert!(b.reason.starts_with("XLOCK holds"), "{sql:?}");
            allowed(fixed);
        }
        let snapshot_run = Policy {
            snapshot: true,
            ..READ_ONLY
        };
        let held = "SELECT * FROM t WITH (HOLDLOCK)";
        assert_eq!(blocked(held).advice, FOR_ONE_VIEW);
        assert!(check(held, snapshot_run).is_err(), "the flag alone");
        assert_eq!(check("SELECT * FROM t", snapshot_run), Ok(()));
    }

    // Each is a column's, or an error on both servers that sets nothing (102, 195).
    #[test]
    fn what_only_looks_like_a_contention_setting_passes() {
        for sql in [
            "UPDATE #t SET lock_timeout = 99999, deadlock_priority = 10",
            "UPDATE #t SET deadlock_priority += 10",
            "UPDATE #t SET lock_timeout -= 1",
            "UPDATE @t SET lock_timeout.x = 1",
            "SELECT lock_timeout, deadlock_priority FROM dbo.T",
            "SELECT @@LOCK_TIMEOUT",
            "SET [LOCK_TIMEOUT] 99999",
            "SET NOCOUNT, LOCK_TIMEOUT 99999",
            "SET LOCK_TIMEOUT",
            "SET LOCK_TIMEOUT -1.0",
            "SET LOCK_TIMEOUT -0x1",
            "SET DEADLOCK_PRIORITY +10",
            "SET DEADLOCK_PRIORITY -4e0",
            "SELECT 'SET LOCK_TIMEOUT -1' -- SET DEADLOCK_PRIORITY HIGH",
        ] {
            allowed(sql);
        }
    }

    // A refusal under an open `TOP (` waits for its clause, as the others do, and the earliest
    // keyword's comes first.
    #[test]
    fn a_contention_refusal_takes_its_place_in_the_text() {
        let first = |sql: &str| blocked(sql).reason;
        assert_eq!(
            first("DELETE TOP (SELECT 1 FROM t ([XLOCK])) FROM dbo.T"),
            "DELETE dbo.T would write"
        );
        for sql in [
            "DELETE TOP (SELECT 1 FROM t ([XLOCK])) FROM #t",
            "SELECT * FROM t ([XLOCK]); DELETE dbo.T",
        ] {
            assert!(first(sql).starts_with("XLOCK holds"), "{sql:?}");
        }
        assert!(first("SET LOCK_TIMEOUT -1; DELETE dbo.T").starts_with("SET LOCK_TIMEOUT -1"));
        // Under --check too: a refused write is refused there as well.
        let under_check = Policy {
            compile_only: true,
            ..READ_ONLY
        };
        assert!(check("SELECT * FROM t WITH (XLOCK)", under_check).is_err());
        let writes = Policy {
            writes: true,
            ..READ_ONLY
        };
        assert_eq!(check("SELECT * FROM t WITH (XLOCK)", writes), Ok(()));
    }
}
