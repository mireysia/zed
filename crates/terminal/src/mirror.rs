//! A terminal that follows the output of a program without ever answering it, so that a server
//! can describe the screen to a client that missed some of that output.
//!
//! The description is a snapshot: escape sequences that any terminal emulator can replay.

use std::path::PathBuf;

use crate::{
    alacritty::snapshot::MirrorTerm,
    pty_info::{ProcessIdGetter, PtyProcessInfo},
};

/// Changes whenever the escape sequences of a snapshot change meaning.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
/// Operating system commands longer than this are dropped from the mirror, which would otherwise
/// buffer them whole: the parser does not bound them.
pub const MAX_MIRRORED_OSC_LEN: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotKind {
    /// Rebuilds the terminal, history included, in a new terminal of the same size.
    Full,
    /// Redraws the screen and restores the state over a terminal that missed some output,
    /// without history.
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorSize {
    pub columns: usize,
    pub lines: usize,
}

pub struct Snapshot {
    /// The state is that after the output before this offset.
    pub offset: u64,
    pub size: MirrorSize,
    pub vt: Vec<u8>,
}

pub struct TerminalMirror {
    term: MirrorTerm,
    tracker: SequenceTracker,
    parsed: Vec<u8>,
    position: u64,
    boundary: u64,
    history_limit: usize,
}

impl TerminalMirror {
    pub fn new(size: MirrorSize, history_limit: usize) -> Self {
        Self {
            term: MirrorTerm::new(size.columns, size.lines, history_limit),
            tracker: SequenceTracker::default(),
            parsed: Vec::new(),
            position: 0,
            boundary: 0,
            history_limit,
        }
    }

    /// The memory a mirror of this size can take once its history is full.
    pub fn memory_capacity(size: MirrorSize, history_limit: usize) -> usize {
        MirrorTerm::memory_capacity(size.columns, size.lines, history_limit) + MAX_MIRRORED_OSC_LEN
    }

    pub fn advance(&mut self, bytes: &[u8]) {
        self.parsed.clear();
        if let Some(boundary) = self.tracker.advance(bytes, &mut self.parsed) {
            self.boundary = self.position + boundary as u64;
        }
        self.position += bytes.len() as u64;
        self.term.advance(&self.parsed);
    }

    /// The number of bytes of output so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// The last offset between two sequences of the output. The state of the mirror is the
    /// state after the output before it: the bytes after it start a sequence that changes
    /// nothing until it ends.
    pub fn boundary(&self) -> u64 {
        self.boundary
    }

    pub fn at_sequence_boundary(&self) -> bool {
        self.boundary == self.position
    }

    pub fn resize(&mut self, size: MirrorSize) {
        self.term.resize(size.columns, size.lines);
    }

    pub fn size(&self) -> MirrorSize {
        let (columns, lines) = self.term.size();
        MirrorSize { columns, lines }
    }

    /// Clears the screen and history the way the client does.
    pub fn clear(&mut self) {
        self.term.clear();
    }

    /// `history_lines` bounds the history of a full snapshot, the whole history when `None`.
    pub fn snapshot(&mut self, kind: SnapshotKind, history_lines: Option<usize>) -> Snapshot {
        Snapshot {
            offset: self.boundary,
            size: self.size(),
            vt: self.term.snapshot(kind, history_lines),
        }
    }

    pub fn title(&self) -> Option<String> {
        self.term.title()
    }

    /// Answers the program asked for, which the mirror dropped.
    pub fn dropped_answers(&self) -> usize {
        self.term.dropped_answers()
    }

    pub fn history_lines(&self) -> usize {
        self.term.history_lines()
    }

    pub fn history_limit(&self) -> usize {
        self.history_limit
    }

    /// Bounds the history, dropping its oldest lines beyond the limit.
    pub fn set_history_limit(&mut self, history_limit: usize) {
        self.history_limit = history_limit;
        self.term.set_history_limit(history_limit);
    }

    pub fn memory_estimate(&self) -> usize {
        self.term.memory_estimate() + self.tracker.held_osc.capacity()
    }
}

/// The program in the foreground of a terminal: the shell, or a program the shell started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForegroundProcess {
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
}

pub struct ForegroundProcessInfo(PtyProcessInfo);

impl ForegroundProcessInfo {
    /// `master` is the master side of the pseudo-terminal of the process `pid`, which must stay
    /// open as long as this.
    pub fn new(master: i32, pid: u32) -> Self {
        Self(PtyProcessInfo::new(ProcessIdGetter::new(master, pid)))
    }

    pub fn load(&self) -> Option<ForegroundProcess> {
        let info = self.0.load()?;
        Some(ForegroundProcess {
            name: info.name,
            argv: info.argv,
            cwd: info.cwd,
        })
    }
}

/// States of the parser that matter to find the boundaries of sequences: those of `vte`, with
/// the states that leave on the same bytes merged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ParserState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsIgnore,
    DcsPassthrough,
    Osc,
    SosPmApc,
}

/// Follows the output byte by byte, as `vte` parses it, to find where sequences start and end.
/// Also filters what the mirror parses: an operating system command reaches it once complete,
/// or never when it is too long.
#[derive(Default)]
struct SequenceTracker {
    state: ParserState,
    /// Continuation bytes the current UTF-8 character still needs, and their range.
    utf8_remaining: u8,
    utf8_range: (u8, u8),
    /// The operating system command being received, after its `ESC ]`.
    held_osc: Vec<u8>,
    /// Set once an operating system command is too long, until it ends.
    dropping_osc: bool,
}

const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const ST_C1: u8 = 0x9c;

impl SequenceTracker {
    fn at_boundary(&self) -> bool {
        self.state == ParserState::Ground && self.utf8_remaining == 0
    }

    /// Follows `bytes`, appending to `parsed` what the mirror must parse. Returns the last
    /// position in `bytes`, its end included, at which the output was between two sequences.
    fn advance(&mut self, bytes: &[u8], parsed: &mut Vec<u8>) -> Option<usize> {
        let mut boundary = None;
        for (index, byte) in bytes.iter().enumerate() {
            if self.at_boundary() {
                boundary = Some(index);
            }
            self.step(*byte, parsed);
        }
        if self.at_boundary() {
            boundary = Some(bytes.len());
        }
        boundary
    }

    fn step(&mut self, byte: u8, parsed: &mut Vec<u8>) {
        use ParserState::*;

        if self.state == Osc {
            self.step_osc(byte, parsed);
            return;
        }
        parsed.push(byte);
        // Cancels and escapes interrupt every sequence, but not the ground state, where they
        // are a control character and the start of a sequence.
        if self.state != Ground {
            match byte {
                CAN | SUB => {
                    self.state = Ground;
                    return;
                }
                ESC => {
                    self.state = Escape;
                    return;
                }
                _ => {}
            }
        }
        self.state = match (self.state, byte) {
            (Ground, ESC) => {
                self.utf8_remaining = 0;
                Escape
            }
            (Ground, _) => {
                self.step_utf8(byte);
                Ground
            }
            (Escape, 0x20..=0x2f) => EscapeIntermediate,
            (Escape, 0x50) => DcsEntry,
            (Escape, 0x58 | 0x5e | 0x5f) => SosPmApc,
            (Escape, 0x5b) => Csi,
            (Escape, 0x5d) => {
                // The command reaches the mirror once complete, after the escape it already got.
                parsed.pop();
                self.held_osc.clear();
                self.dropping_osc = false;
                Osc
            }
            (Escape | EscapeIntermediate, 0x30..=0x7e) => Ground,
            (Csi, 0x40..=0x7e) => Ground,
            (DcsEntry | DcsParam, 0x20..=0x2f) => DcsIntermediate,
            (DcsEntry, 0x30..=0x3f) => DcsParam,
            (DcsParam, 0x3c..=0x3f) | (DcsIntermediate, 0x30..=0x3f) => DcsIgnore,
            (DcsEntry | DcsParam | DcsIntermediate, 0x40..=0x7e) => DcsPassthrough,
            (DcsPassthrough, ST_C1) => Ground,
            (state, _) => state,
        };
    }

    fn step_osc(&mut self, byte: u8, parsed: &mut Vec<u8>) {
        let terminator = matches!(byte, BEL | CAN | SUB | ESC);
        if !terminator {
            if !self.dropping_osc {
                self.held_osc.push(byte);
                if self.held_osc.len() > MAX_MIRRORED_OSC_LEN {
                    // The mirror got the escape only: a cancel there does nothing.
                    self.dropping_osc = true;
                    self.held_osc = Vec::new();
                    parsed.push(CAN);
                }
            }
            return;
        }
        let dropped = std::mem::take(&mut self.dropping_osc);
        if !dropped {
            parsed.push(b']');
            parsed.append(&mut self.held_osc);
        }
        // After a cancel, the mirror is in the ground state, where a bell rings.
        if !(dropped && byte == BEL) {
            parsed.push(byte);
        }
        self.state = if byte == ESC {
            ParserState::Escape
        } else {
            ParserState::Ground
        };
    }

    fn step_utf8(&mut self, byte: u8) {
        if self.utf8_remaining > 0 {
            let (low, high) = self.utf8_range;
            if (low..=high).contains(&byte) {
                self.utf8_remaining -= 1;
                self.utf8_range = (0x80, 0xbf);
                return;
            }
            // `vte` prints a replacement character, then parses this byte afresh.
            self.utf8_remaining = 0;
        }
        (self.utf8_remaining, self.utf8_range) = match byte {
            0xc2..=0xdf => (1, (0x80, 0xbf)),
            0xe0 => (2, (0xa0, 0xbf)),
            0xe1..=0xec | 0xee..=0xef => (2, (0x80, 0xbf)),
            0xed => (2, (0x80, 0x9f)),
            0xf0 => (3, (0x90, 0xbf)),
            0xf1..=0xf3 => (3, (0x80, 0xbf)),
            0xf4 => (3, (0x80, 0x8f)),
            _ => (0, (0x80, 0xbf)),
        };
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const SIZE: MirrorSize = MirrorSize {
        columns: 40,
        lines: 10,
    };

    /// Records what `vte` prints.
    #[derive(Default)]
    struct Printed(Vec<char>);

    impl vte::Perform for Printed {
        fn print(&mut self, character: char) {
            self.0.push(character);
        }
    }

    fn fragment() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            prop::sample::select(vec![
                vec![ESC],
                b"[".to_vec(),
                b"]".to_vec(),
                b"P".to_vec(),
                b"X".to_vec(),
                b"^".to_vec(),
                b"_".to_vec(),
                b"\\".to_vec(),
                vec![BEL],
                vec![CAN],
                vec![SUB],
                vec![ST_C1],
                b"1".to_vec(),
                b";".to_vec(),
                b":".to_vec(),
                b"?".to_vec(),
                b" ".to_vec(),
                b"$".to_vec(),
                b"m".to_vec(),
                b"q".to_vec(),
                b"A".to_vec(),
                vec![0x7f],
                vec![0xc3],
                vec![0xe2],
                vec![0xf0],
                vec![0xed],
                vec![0x9b],
                "é".as_bytes().to_vec(),
                "漢".as_bytes().to_vec(),
            ]),
            any::<u8>().prop_map(|byte| vec![byte]),
            (0x80..0xc0u8).prop_map(|byte| vec![byte]),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2048))]

        /// At every boundary the tracker finds, `vte` is back in its ground state: a printable
        /// character after it is printed.
        #[test]
        fn boundaries_are_where_vte_is_in_its_ground_state(
            fragments in prop::collection::vec(fragment(), 0..40),
        ) {
            let bytes = fragments.concat();
            let mut tracker = SequenceTracker::default();
            let mut parsed = Vec::new();
            for end in 0..=bytes.len() {
                if end > 0 {
                    tracker.advance(&bytes[end - 1..end], &mut parsed);
                }
                if !tracker.at_boundary() {
                    continue;
                }
                let mut parser = vte::Parser::new();
                let mut printed = Printed::default();
                parser.advance(&mut printed, &bytes[..end]);
                printed.0.clear();
                parser.advance(&mut printed, b"Z");
                prop_assert_eq!(&printed.0, &vec!['Z'], "after {:?}", &bytes[..end]);
            }
        }

        /// What the mirror parses is the output, an operating system command arriving whole
        /// instead of byte by byte: the boundaries and the parsed bytes do not depend on how the
        /// output was split.
        #[test]
        fn the_mirror_parses_the_output(
            fragments in prop::collection::vec(fragment(), 0..40),
            split in any::<prop::sample::Index>(),
        ) {
            let bytes = fragments.concat();
            let split = split.index(bytes.len() + 1);
            let mut whole = SequenceTracker::default();
            let mut whole_parsed = Vec::new();
            let whole_boundary = whole.advance(&bytes, &mut whole_parsed);

            let mut parts = SequenceTracker::default();
            let mut parts_parsed = Vec::new();
            let first_boundary = parts.advance(&bytes[..split], &mut parts_parsed);
            let second_boundary = parts.advance(&bytes[split..], &mut parts_parsed);
            let parts_boundary = second_boundary.map(|boundary| boundary + split).or(first_boundary);

            prop_assert_eq!(whole_boundary, parts_boundary);
            prop_assert_eq!(&whole_parsed, &parts_parsed);
            let held = whole.held_osc.len() + usize::from(whole.state == ParserState::Osc);
            prop_assert_eq!(whole_parsed.len() + held, bytes.len());
        }
    }

    #[test]
    fn snapshots_are_dated_at_the_last_boundary() {
        let mut mirror = TerminalMirror::new(SIZE, 100);
        mirror.advance(b"hello \x1b[3");
        assert_eq!(mirror.position(), 9);
        assert_eq!(mirror.boundary(), 6, "before the unfinished sequence");
        assert!(!mirror.at_sequence_boundary());
        assert_eq!(mirror.snapshot(SnapshotKind::Full, None).offset, 6);

        mirror.advance(b"1mworld\xe6\xbc");
        assert_eq!(mirror.boundary(), 16, "before the unfinished character");
        mirror.advance(b"\xa2");
        assert!(mirror.at_sequence_boundary());
        assert_eq!(mirror.boundary(), 19);
    }

    #[test]
    fn long_operating_system_commands_are_dropped() {
        let mut mirror = TerminalMirror::new(SIZE, 100);
        mirror.advance(b"\x1b]2;a title\x07");
        assert_eq!(mirror.title().as_deref(), Some("a title"));

        let baseline = mirror.memory_estimate();
        mirror.advance(b"\x1b]2;");
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..10 {
            mirror.advance(&chunk);
            assert!(mirror.memory_estimate() <= baseline + 2 * MAX_MIRRORED_OSC_LEN);
        }
        mirror.advance(b"\x07after");
        assert_eq!(
            mirror.title().as_deref(),
            Some("a title"),
            "the long title is dropped"
        );
        assert!(mirror.at_sequence_boundary());

        let snapshot = mirror.snapshot(SnapshotKind::Full, None);
        let mut copy = TerminalMirror::new(SIZE, 100);
        copy.advance(&snapshot.vt);
        let visible = String::from_utf8_lossy(&snapshot.vt).into_owned();
        assert!(visible.contains("after"), "{visible:?}");
        assert_eq!(copy.title().as_deref(), Some("a title"));
    }

    #[test]
    fn operating_system_commands_split_across_reads_still_apply() {
        let mut mirror = TerminalMirror::new(SIZE, 100);
        for part in [&b"\x1b]0;spl"[..], b"it ti", b"tle\x1b", b"\\text"] {
            mirror.advance(part);
        }
        assert_eq!(mirror.title().as_deref(), Some("split title"));
        assert!(mirror.at_sequence_boundary());
    }

    /// A refresh is sent to a client that fell behind: with the history, a slow link would
    /// never see the end of them.
    #[test]
    fn refreshes_never_carry_history() {
        let mut mirror = TerminalMirror::new(SIZE, 100);
        for line in 0..50 {
            mirror.advance(format!("history line {line}\r\n").as_bytes());
        }
        let refresh =
            String::from_utf8_lossy(&mirror.snapshot(SnapshotKind::Refresh, None).vt).into_owned();
        assert!(!refresh.contains("history line 0\x1b"), "{refresh:?}");
        assert!(refresh.contains("history line 49"));
        let full =
            String::from_utf8_lossy(&mirror.snapshot(SnapshotKind::Full, None).vt).into_owned();
        assert!(full.contains("history line 0\x1b"));
    }

    /// The mirror follows a program that the client answers: answering too would give it two
    /// answers.
    #[test]
    fn the_mirror_never_answers() {
        let mut mirror = TerminalMirror::new(SIZE, 100);
        let queries: &[&[u8]] = &[
            b"\x1b[c",
            b"\x1b[>c",
            b"\x1b[5n",
            b"\x1b[6n",
            b"\x1b[14t",
            b"\x1b[18t",
            b"\x1b[21t",
            b"\x1b[?25$p",
            b"\x1bP$qm\x1b\\",
            b"\x1b]10;?\x07",
            b"\x1b]4;1;?\x07",
            b"\x1b]50;?\x07",
            b"\x1b]52;c;?\x07",
        ];
        for query in queries {
            mirror.advance(query);
        }
        // Each answer alacritty would have sent reached the mirror's listener, which has no way
        // to write to the program: it only counts them.
        assert!(
            mirror.dropped_answers() >= 7,
            "{} answers dropped",
            mirror.dropped_answers()
        );
    }
}
