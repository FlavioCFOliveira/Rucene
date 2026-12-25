//! A backtracking matcher over UTF-16 units with the semantics of
//! `java.util.regex`.
//!
//! `Pattern.compile` builds a graph of nodes, each with a `next` node and a
//! `match(matcher, i, seq)` method that matches the node at `i` and then calls
//! its `next`. What a pattern matches, and which groups it reports, follows
//! from that shape: a node that repeats a sub-pattern as an atom does not
//! backtrack into it, a look-ahead or an atomic group leaves the groups it
//! set in place when what follows fails, a `(a)*` whose tail succeeded
//! rewrites its group on the way out, a loop ends at its first iteration that
//! matches the empty string. This module builds the same graph
//! ([`Program`]) and runs the same steps ([`State`]).
//!
//! The behaviour is that of JDK 25. Its `Pattern.java` was read as the
//! specification; the code is this port's: the nodes lie in one array, and
//! the recursion of `match` is written out as a stack of [`Frame`]s, each
//! holding what a caller does with the answer of the node it called. A
//! pattern that makes Java's matcher overflow its stack is therefore matched
//! here, and answers what Java answers with a larger stack.

use std::sync::LazyLock;

use super::classes::{CharClass, Property};
use super::unicode::{
    code_point_at, code_point_before, code_points, is_high, is_low, next_boundary, nfc,
};
use super::{
    ascii_to_lower, to_lower, to_upper, word, Assertion, Fold, Greed, GroupKind, Node, MAX_REPS,
};

/// The node every other node's `next` starts as, Java's `Pattern.accept`: it
/// ends an atom, a condition or a look-ahead.
const ACCEPT: u32 = 0;
/// Java's `Pattern.lastAccept`, the end of the pattern.
const LAST_ACCEPT: u32 = 1;
/// Java's `LookBehindEndNode`.
const LOOK_BEHIND_END: u32 = 2;

/// `MAX_REPS`, as the `int` Java compares counts with.
const MAX: i32 = MAX_REPS as i32;

/// A node of the graph. Its `next` is in [`Program::next`].
enum Op {
    Accept,
    LastAccept,
    LookBehindEnd,
    /// A node that only goes on: the end of a non-capturing group.
    Pass,
    /// The end of the body of a [`Op::GroupCurly`]: Java's `GroupTail` in its
    /// "group reference case".
    BodyEnd,
    Begin,
    End,
    Caret {
        unix: bool,
    },
    Dollar {
        unix: bool,
        multiline: bool,
    },
    LastMatch,
    /// `\b` (`both`) or `\B`.
    Bound {
        both: bool,
        unicode: bool,
    },
    GraphemeBound,
    LineEnding,
    Grapheme,
    /// `CharProperty`, by index into [`Program::classes`].
    Char(u32),
    /// `NFCCharProperty`.
    Nfc(u32),
    /// A slice of characters without unpaired surrogates, compared by unit.
    Units(Box<[u16]>),
    /// `SliceS`, `SliceIS` or `SliceUS`, compared by code point.
    Slice(Box<[u32]>, Fold),
    BackRef(usize),
    CaseInsensitiveBackRef {
        group: usize,
        unicode: bool,
    },
    Ques {
        atom: u32,
        kind: Ques,
    },
    /// `CharPropertyGreedy`.
    CharGreedy {
        class: u32,
        min: i32,
    },
    Curly {
        atom: u32,
        min: i32,
        max: i32,
        greed: Greed,
    },
    /// `GroupCurly`; `group` is the index of the group it captures.
    GroupCurly {
        atom: u32,
        min: i32,
        max: i32,
        greed: Greed,
        group: Option<usize>,
    },
    BranchConn,
    /// The alternatives, `None` for an empty one, and their `BranchConn`.
    Branch {
        atoms: Vec<Option<u32>>,
        conn: u32,
    },
    GroupHead {
        local: usize,
    },
    GroupTail {
        local: usize,
        group: Option<usize>,
    },
    Prolog {
        body: u32,
    },
    Loop {
        body: u32,
        count: usize,
        begin: usize,
        min: i32,
        max: i32,
        lazy: bool,
        /// The index of the set of positions the loop failed at,
        /// Java's `posIndex`.
        failed: Option<usize>,
    },
    /// `Pos`, or `Neg` when `negative`.
    LookAhead {
        cond: u32,
        negative: bool,
    },
    /// `Behind` and `NotBehind`, by code point (`BehindS`, `NotBehindS`) when
    /// `supplementary`.
    LookBehind {
        cond: u32,
        min: i32,
        max: i32,
        negative: bool,
        supplementary: bool,
    },
}

/// How a `Ques` node matches, `Pattern.Qtype`.
#[derive(Clone, Copy)]
enum Ques {
    Greedy,
    Lazy,
    Possessive,
    Independent,
}

/// What `study` learns of a node and all that follow it, `Pattern.TreeInfo`.
///
/// The lengths wrap as Java's `int`s do, which is observable: the maximum
/// length of `a+b+` wraps to -2, and `(?<=a+b+)c` never matches.
#[derive(Clone, Copy)]
pub(super) struct TreeInfo {
    pub(super) min_length: i32,
    pub(super) max_length: i32,
    pub(super) max_valid: bool,
    pub(super) deterministic: bool,
}

impl TreeInfo {
    fn new() -> Self {
        Self {
            min_length: 0,
            max_length: 0,
            max_valid: true,
            deterministic: true,
        }
    }
}

/// How the search for a match moves, the `root` node of a `Pattern`.
enum Root {
    /// `Begin`: the only attempt is where the search starts.
    Begin,
    /// `Start`, or `StartS` when `supplementary`, which does not start an
    /// attempt at the low half of a surrogate pair. `whole_pairs` is set for
    /// the search `BnMS` makes, which never matches from inside a pair, the
    /// start of the search included.
    Start {
        min_length: i32,
        supplementary: bool,
        whole_pairs: bool,
    },
}

/// A compiled pattern, Java's graph of nodes from `matchRoot`.
pub(super) struct Program {
    ops: Vec<Op>,
    next: Vec<u32>,
    classes: Vec<CharClass>,
    match_root: u32,
    root: Root,
    local_count: usize,
    failed_count: usize,
    has_group_ref: bool,
}

impl std::fmt::Debug for Program {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Program")
            .field("nodes", &self.ops.len())
            .finish_non_exhaustive()
    }
}

impl Program {
    /// Builds the graph of a parsed pattern.
    ///
    /// Equivalent to the part of `Pattern.compile()` that makes `matchRoot`
    /// and `root`. `supplementary` is the parser's `hasSupplementary`.
    pub(super) fn new(node: &Node, bits: &[[bool; 256]], supplementary: bool) -> Self {
        let mut builder = Builder::new(bits);
        let match_root = builder.expr(node, LAST_ACCEPT);
        // The greedy loops keep the positions they failed at, against
        // exponential backtracking, when the pattern has no back reference.
        let mut failed_count = 0;
        if !builder.has_group_ref {
            for at in std::mem::take(&mut builder.top_closures) {
                if let Op::Loop { failed, .. } = &mut builder.ops[at as usize] {
                    *failed = Some(failed_count);
                    failed_count += 1;
                }
            }
        }
        let info = builder.study(match_root);
        let root = match &builder.ops[match_root as usize] {
            Op::Begin => Root::Begin,
            op => {
                // `BnM.optimize`, for a slice of four characters or more:
                // the same leftmost search, by whole pairs when the slice
                // holds a supplementary character or a surrogate.
                let whole_pairs = match op {
                    Op::Units(units) => {
                        units.iter().any(|&unit| is_high(unit)) && code_points(units).len() >= 4
                    }
                    Op::Slice(chars, Fold::None) => chars.len() >= 4,
                    _ => false,
                };
                Root::Start {
                    min_length: info.min_length,
                    supplementary: supplementary || whole_pairs,
                    whole_pairs,
                }
            }
        };
        Self {
            ops: builder.ops,
            next: builder.next,
            classes: builder.classes,
            match_root,
            root,
            local_count: builder.local_count,
            failed_count,
            has_group_ref: builder.has_group_ref,
        }
    }

    /// What `study` finds of the body of a look-behind, which Java refuses
    /// when `max_valid` is false.
    pub(super) fn study_look_behind(body: &Node, bits: &[[bool; 256]]) -> TreeInfo {
        let mut builder = Builder::new(bits);
        let head = builder.expr(body, LOOK_BEHIND_END);
        builder.study(head)
    }
}

/// Builds the nodes, as `expr`, `sequence`, `group0` and `closure` of
/// `Pattern` do from the text.
struct Builder<'a> {
    bits: &'a [[bool; 256]],
    ops: Vec<Op>,
    next: Vec<u32>,
    classes: Vec<CharClass>,
    /// The number of capturing groups opened, `capturingGroupCount - 1`.
    groups: usize,
    local_count: usize,
    has_group_ref: bool,
    /// The greedy unbounded loops outside any other closure and any
    /// look-behind, `topClosureNodes`.
    top_closures: Vec<u32>,
}

impl<'a> Builder<'a> {
    fn new(bits: &'a [[bool; 256]]) -> Self {
        Self {
            bits,
            ops: vec![Op::Accept, Op::LastAccept, Op::LookBehindEnd],
            next: vec![ACCEPT; 3],
            classes: Vec::new(),
            groups: 0,
            local_count: 0,
            has_group_ref: false,
            top_closures: Vec::new(),
        }
    }

    fn push(&mut self, op: Op) -> u32 {
        let at = u32::try_from(self.ops.len()).expect("INVARIANT: fewer than 2^32 nodes");
        self.ops.push(op);
        self.next.push(ACCEPT);
        at
    }

    fn link(&mut self, from: u32, to: u32) {
        self.next[from as usize] = to;
    }

    fn new_local(&mut self) -> usize {
        self.local_count += 1;
        self.local_count - 1
    }

    /// `expr(end)`: the first node of `node`, whose last one goes on to
    /// `end`; `end` itself when `node` is empty.
    fn expr(&mut self, node: &Node, end: u32) -> u32 {
        let Node::Alternation(branches) = node else {
            return self.sequence(node, end).0;
        };
        // Java makes the `BranchConn` when it meets the second alternative;
        // only its place in the array differs.
        let conn = self.push(Op::BranchConn);
        self.link(conn, end);
        let mut atoms = Vec::with_capacity(branches.len());
        for branch in branches {
            let (head, _) = self.sequence(branch, conn);
            // An empty alternative goes on directly.
            atoms.push((head != conn).then_some(head));
        }
        self.push(Op::Branch { atoms, conn })
    }

    /// `sequence(end)`: the first and the last node; both `end` when `node`
    /// is empty.
    fn sequence(&mut self, node: &Node, end: u32) -> (u32, u32) {
        let nodes = match node {
            Node::Empty => return (end, end),
            Node::Sequence(nodes) => nodes.as_slice(),
            node => std::slice::from_ref(node),
        };
        let mut ends: Option<(u32, u32)> = None;
        for node in nodes {
            let (head, tail) = self.quantified(node);
            ends = Some(match ends {
                None => (head, tail),
                Some((first, last)) => {
                    self.link(last, head);
                    (first, tail)
                }
            });
        }
        let Some((head, tail)) = ends else {
            return (end, end);
        };
        self.link(tail, end);
        (head, tail)
    }

    /// One node of a sequence with its quantifier: the first and the last
    /// node it becomes.
    fn quantified(&mut self, node: &Node) -> (u32, u32) {
        match node {
            Node::Group(kind, body) => self.group(kind, body, None),
            Node::Repeat {
                body,
                min,
                max,
                greed,
                open,
            } => {
                let closure = Closure {
                    min: *min as i32,
                    max: *max as i32,
                    greed: *greed,
                    open: *open,
                };
                if let Node::Group(kind, body) = &**body {
                    return self.group(kind, body, Some(closure));
                }
                let atom = self.atom(body);
                let node = self.closure(atom, closure);
                (node, node)
            }
            node => {
                let atom = self.atom(node);
                (atom, atom)
            }
        }
    }

    /// `closure(prev)`: the node that repeats `atom`.
    fn closure(&mut self, atom: u32, closure: Closure) -> u32 {
        let Closure {
            min,
            max,
            greed,
            open,
        } = closure;
        if (min, max) == (0, 1) {
            return self.push(Op::Ques {
                atom,
                kind: match greed {
                    Greed::Greedy => Ques::Greedy,
                    Greed::Lazy => Ques::Lazy,
                    Greed::Possessive => Ques::Possessive,
                },
            });
        }
        if let (true, Greed::Greedy, Op::Char(class)) = (open, greed, &self.ops[atom as usize]) {
            let class = *class;
            return self.push(Op::CharGreedy { class, min });
        }
        self.push(Op::Curly {
            atom,
            min,
            max,
            greed,
        })
    }

    /// A node that is neither a group nor a repetition.
    fn atom(&mut self, node: &Node) -> u32 {
        let op = match node {
            Node::Char(pred) => {
                self.classes.push(CharClass::of(pred, self.bits));
                Op::Char(self.classes.len() as u32 - 1)
            }
            Node::Canonical(pred) => {
                self.classes.push(CharClass::of(pred, self.bits));
                Op::Nfc(self.classes.len() as u32 - 1)
            }
            Node::Slice(chars, Fold::None)
                if chars.iter().all(|&c| char::from_u32(c).is_some()) =>
            {
                let mut units = Vec::with_capacity(chars.len());
                for c in chars.iter().filter_map(|&c| char::from_u32(c)) {
                    units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
                }
                Op::Units(units.into())
            }
            Node::Slice(chars, fold) => Op::Slice(
                chars
                    .iter()
                    .map(|&c| match fold {
                        Fold::None => c,
                        Fold::Ascii => ascii_to_lower(c),
                        Fold::Unicode => to_lower(to_upper(c)),
                    })
                    .collect(),
                *fold,
            ),
            Node::BackRef { group, casei } => {
                self.has_group_ref = true;
                match casei {
                    None => Op::BackRef(*group),
                    Some(unicode) => Op::CaseInsensitiveBackRef {
                        group: *group,
                        unicode: *unicode,
                    },
                }
            }
            Node::LineEnding => Op::LineEnding,
            Node::Grapheme => Op::Grapheme,
            Node::Assertion(assertion) => match *assertion {
                Assertion::Begin => Op::Begin,
                Assertion::End => Op::End,
                Assertion::Caret { unix } => Op::Caret { unix },
                Assertion::Dollar { unix, multiline } => Op::Dollar { unix, multiline },
                Assertion::LastMatch => Op::LastMatch,
                Assertion::Bound { both, unicode } => Op::Bound { both, unicode },
                Assertion::GraphemeBound => Op::GraphemeBound,
            },
            // `Pattern.atom()` makes a slice of no character where a quantifier
            // follows no atom (`a*{2}`, `{2}`).
            Node::Empty => Op::Units(Box::default()),
            Node::Sequence(_) | Node::Alternation(_) | Node::Group(..) | Node::Repeat { .. } => {
                unreachable!("INVARIANT: the parser repeats and sequences atoms and groups only")
            }
        };
        self.push(op)
    }

    /// `group0()`: a group and its quantifier, the first and the last node.
    fn group(&mut self, kind: &GroupKind, body: &Node, closure: Option<Closure>) -> (u32, u32) {
        let outer_closures = self.top_closures.len();
        let (head, tail, begin, group) = match kind {
            GroupKind::Capturing | GroupKind::Named(_) => {
                let local = self.new_local();
                self.groups += 1;
                let group = self.groups;
                let head = self.push(Op::GroupHead { local });
                let tail = self.push(Op::GroupTail {
                    local,
                    group: Some(group),
                });
                let first = self.expr(body, tail);
                self.link(head, first);
                (head, tail, local, Some(group))
            }
            GroupKind::NonCapturing if closure.is_some() => {
                let local = self.new_local();
                let head = self.push(Op::GroupHead { local });
                let tail = self.push(Op::GroupTail { local, group: None });
                let first = self.expr(body, tail);
                self.link(head, first);
                (head, tail, local, None)
            }
            // Below, the position Java's `GroupHead` records is never read.
            GroupKind::NonCapturing => {
                let tail = self.push(Op::Pass);
                return (self.expr(body, tail), tail);
            }
            GroupKind::Atomic => {
                let atom = self.expr(body, ACCEPT);
                let node = self.push(Op::Ques {
                    atom,
                    kind: Ques::Independent,
                });
                return self.assertion(node, closure);
            }
            GroupKind::LookAhead | GroupKind::NegativeLookAhead => {
                let cond = self.expr(body, ACCEPT);
                let node = self.push(Op::LookAhead {
                    cond,
                    negative: *kind == GroupKind::NegativeLookAhead,
                });
                return self.assertion(node, closure);
            }
            GroupKind::LookBehind {
                negative,
                supplementary,
            } => {
                let cond = self.expr(body, LOOK_BEHIND_END);
                let info = self.study(cond);
                let node = self.push(Op::LookBehind {
                    cond,
                    min: info.min_length,
                    max: info.max_length,
                    negative: *negative,
                    supplementary: *supplementary,
                });
                self.top_closures.truncate(outer_closures);
                return self.assertion(node, closure);
            }
        };
        let Some(closure) = closure else {
            return (head, tail);
        };
        // The loops inside a repeated group keep no failed positions.
        self.top_closures.truncate(outer_closures);
        if closure.greed == Greed::Possessive {
            let node = self.closure(head, closure);
            return (node, node);
        }
        if (closure.min, closure.max) == (0, 1) {
            let conn = self.push(Op::BranchConn);
            self.link(tail, conn);
            let atoms = if closure.greed == Greed::Greedy {
                vec![Some(head), None]
            } else {
                vec![None, Some(head)]
            };
            return (self.push(Op::Branch { atoms, conn }), conn);
        }
        if self.study(head).deterministic {
            self.ops[tail as usize] = Op::BodyEnd;
            let node = self.push(Op::GroupCurly {
                atom: self.next[head as usize],
                min: closure.min,
                max: closure.max,
                greed: closure.greed,
                group,
            });
            return (node, node);
        }
        let count = self.new_local();
        let body = self.push(Op::Loop {
            body: head,
            count,
            begin,
            min: closure.min,
            max: closure.max,
            lazy: closure.greed == Greed::Lazy,
            failed: None,
        });
        if closure.greed == Greed::Greedy && closure.max == MAX {
            self.top_closures.push(body);
        }
        self.link(tail, body);
        (self.push(Op::Prolog { body }), body)
    }

    /// A group that is one node, with its quantifier.
    fn assertion(&mut self, node: u32, closure: Option<Closure>) -> (u32, u32) {
        let node = match closure {
            None => node,
            Some(closure) => self.closure(node, closure),
        };
        (node, node)
    }

    /// `Node.study(TreeInfo)` from `at` on.
    ///
    /// A `Branch` adds its own lengths once all that follows it is studied
    /// from a fresh `TreeInfo`; those sums are kept in `branches` meanwhile.
    fn study(&self, at: u32) -> TreeInfo {
        self.study_with(at, TreeInfo::new())
    }

    fn study_with(&self, mut at: u32, mut info: TreeInfo) -> TreeInfo {
        let mut branches: Vec<(i32, i32, bool)> = Vec::new();
        loop {
            match &self.ops[at as usize] {
                Op::Accept | Op::BranchConn => break,
                Op::Char(_) => {
                    info.min_length = info.min_length.wrapping_add(1);
                    info.max_length = info.max_length.wrapping_add(1);
                }
                Op::Units(units) => {
                    let len = code_points(units).len() as i32;
                    info.min_length = info.min_length.wrapping_add(len);
                    info.max_length = info.max_length.wrapping_add(len);
                }
                Op::Slice(chars, _) => {
                    info.min_length = info.min_length.wrapping_add(chars.len() as i32);
                    info.max_length = info.max_length.wrapping_add(chars.len() as i32);
                }
                Op::LineEnding => {
                    info.min_length = info.min_length.wrapping_add(1);
                    info.max_length = info.max_length.wrapping_add(2);
                }
                Op::Grapheme | Op::Nfc(_) => {
                    info.min_length = info.min_length.wrapping_add(1);
                    info.deterministic = false;
                }
                Op::BackRef(_) | Op::CaseInsensitiveBackRef { .. } => info.max_valid = false,
                Op::Ques { atom, kind } => {
                    let min_length = info.min_length;
                    info = self.study_with(*atom, info);
                    if !matches!(kind, Ques::Independent) {
                        info.min_length = min_length;
                        info.deterministic = false;
                    }
                }
                Op::CharGreedy { min, .. } => {
                    info.min_length = info.min_length.wrapping_add(*min);
                    if info.max_valid {
                        info.max_length = info.max_length.wrapping_add(MAX);
                    }
                    info.deterministic = false;
                }
                Op::Curly { atom, min, max, .. } | Op::GroupCurly { atom, min, max, .. } => {
                    let atom = self.study(*atom);
                    let min_length = atom
                        .min_length
                        .wrapping_mul(*min)
                        .wrapping_add(info.min_length);
                    info.min_length = if min_length < info.min_length {
                        0xFFF_FFFF
                    } else {
                        min_length
                    };
                    if info.max_valid && atom.max_valid {
                        let max_length = atom
                            .max_length
                            .wrapping_mul(*max)
                            .wrapping_add(info.max_length);
                        info.max_valid = max_length >= info.max_length;
                        info.max_length = max_length;
                    } else {
                        info.max_length = atom.max_length;
                        info.max_valid = false;
                    }
                    info.deterministic = info.deterministic && atom.deterministic && min == max;
                }
                Op::Branch { atoms, conn } => {
                    let (mut min_length, mut max_length) = (i32::MAX, -1);
                    let mut max_valid = info.max_valid;
                    for atom in atoms {
                        let atom = match atom {
                            Some(atom) => self.study(*atom),
                            None => TreeInfo::new(),
                        };
                        min_length = min_length.min(atom.min_length);
                        max_length = max_length.max(atom.max_length);
                        max_valid &= atom.max_valid;
                    }
                    branches.push((
                        info.min_length.wrapping_add(min_length),
                        info.max_length.wrapping_add(max_length),
                        max_valid,
                    ));
                    info = TreeInfo::new();
                    at = *conn;
                }
                Op::Prolog { .. } | Op::Loop { .. } => {
                    info.max_valid = false;
                    info.deterministic = false;
                    break;
                }
                Op::LastAccept
                | Op::LookBehindEnd
                | Op::Pass
                | Op::BodyEnd
                | Op::Begin
                | Op::End
                | Op::Caret { .. }
                | Op::Dollar { .. }
                | Op::LastMatch
                | Op::Bound { .. }
                | Op::GraphemeBound
                | Op::GroupHead { .. }
                | Op::GroupTail { .. }
                | Op::LookAhead { .. }
                | Op::LookBehind { .. } => {}
            }
            at = self.next[at as usize];
        }
        while let Some((min_length, max_length, max_valid)) = branches.pop() {
            info.min_length = info.min_length.wrapping_add(min_length);
            info.max_length = info.max_length.wrapping_add(max_length);
            info.max_valid &= max_valid;
            info.deterministic = false;
        }
        info
    }
}

/// A quantifier. `open` tells one written without a maximum, which Java
/// studies differently from one whose maximum is `MAX_REPS`.
#[derive(Clone, Copy)]
struct Closure {
    min: i32,
    max: i32,
    greed: Greed,
    open: bool,
}

/// What a node that called another does with its answer. `at` is the calling
/// node and `i` the position it was matched at, or has come to.
enum Frame {
    /// `GroupHead`, `Prolog`: the local returns to its value.
    Local {
        local: usize,
        value: i32,
    },
    /// `Loop`: the count returns to its value when the call fails.
    Count {
        local: usize,
        value: i32,
    },
    /// `GroupTail`, `GroupCurly`: the group returns to its bounds when the
    /// call fails.
    Group {
        group: usize,
        start: i32,
        end: i32,
    },
    Branch {
        at: u32,
        i: usize,
        tried: usize,
    },
    /// A failed call is followed by the node's `next` at `i`.
    ElseNext {
        at: u32,
        i: usize,
    },
    /// A successful call is followed by the node's `next` at `last`.
    ThenNext {
        at: u32,
    },
    QuesGreedy {
        at: u32,
        i: usize,
    },
    QuesLazy {
        at: u32,
        i: usize,
    },
    QuesPossessive {
        at: u32,
        i: usize,
    },
    CharGreedy {
        at: u32,
        i: usize,
        start: usize,
        n: i32,
    },
    /// An iteration below the minimum, of `Curly` or `GroupCurly`.
    Minimum {
        at: u32,
        i: usize,
        n: i32,
    },
    /// `match0` of `Curly` and `GroupCurly`: the first iteration.
    GreedyFirst {
        at: u32,
        i: usize,
        n: i32,
        saved: (i32, i32),
    },
    /// `match0`: an iteration after the first, all of `step` units so far.
    GreedyMore(Greedy),
    /// `match0`: the nested `match0`, made when an iteration has another
    /// length.
    GreedyNested(Greedy),
    /// `match0`: `next`, after `n` iterations.
    GreedyNext(Greedy),
    /// `match1`: `next`, then one more iteration.
    LazyNext {
        at: u32,
        i: usize,
        n: i32,
    },
    LazyMore {
        at: u32,
        i: usize,
        n: i32,
    },
    /// `match2`.
    Possessive {
        at: u32,
        i: usize,
        n: i32,
    },
    /// `Loop.match` past the minimum: the body.
    LoopBody {
        at: u32,
        i: usize,
        count: i32,
    },
    /// `LazyLoop.match` past the minimum: `next`.
    LazyLoopNext {
        at: u32,
        i: usize,
        count: i32,
    },
    /// `LazyLoop.matchInit`: `next`.
    LazyLoopInit {
        at: u32,
        i: usize,
    },
    LookAhead {
        at: u32,
        i: usize,
    },
    LookBehind {
        at: u32,
        i: usize,
        start: i32,
        from: i32,
        outer: i32,
    },
    Nfc {
        at: u32,
        i: usize,
        end: usize,
    },
}

/// The state of a greedy `match0`: `n` iterations matched, the last ones of
/// `step` units, ending at `i`; it backs off down to `min` iterations, then
/// gives the group back its `saved` bounds.
#[derive(Clone, Copy)]
struct Greedy {
    at: u32,
    i: usize,
    step: usize,
    n: i32,
    min: i32,
    saved: (i32, i32),
}

/// The positions a greedy loop failed at, `IntHashSet`: a position is in the
/// set when its mark is the current one, so that the set is emptied at no
/// cost for each search.
#[derive(Default)]
struct Positions {
    marks: Vec<u32>,
    mark: u32,
}

impl Positions {
    fn clear(&mut self) {
        self.mark = self.mark.wrapping_add(1);
        if self.mark == 0 {
            self.marks.fill(0);
            self.mark = 1;
        }
    }

    fn contains(&self, i: usize) -> bool {
        self.marks.get(i) == Some(&self.mark)
    }

    fn add(&mut self, i: usize, text_length: usize) {
        if self.marks.len() <= i {
            self.marks.resize(text_length + 1, 0);
        }
        self.marks[i] = self.mark;
    }
}

/// The fields of `java.util.regex.Matcher` a match reads and writes.
pub(super) struct State {
    /// The bounds of the groups, `-1` when unset, Java's `groups`.
    pub(super) groups: Vec<i32>,
    /// The start of the last match, `-1` when there is none, Java's `first`.
    pub(super) first: i32,
    /// The end of the last match, Java's `last`, which the atoms a match
    /// tries write too.
    pub(super) last: i32,
    /// Java's `oldLast`, where `\G` matches.
    old_last: i32,
    /// Java's `lookbehindTo`.
    look_behind_to: i32,
    /// Whether the match must end at the end of the input, Java's
    /// `acceptMode == ENDANCHOR`.
    anchored: bool,
    locals: Vec<i32>,
    failed: Vec<Positions>,
    frames: Vec<Frame>,
}

impl State {
    /// The state of a new matcher, reset. What only a match of this module
    /// needs is allocated by the first one.
    pub(super) fn new(group_count: usize) -> Self {
        Self {
            groups: vec![-1; (group_count + 1) * 2],
            first: -1,
            last: 0,
            old_last: -1,
            look_behind_to: 0,
            anchored: false,
            locals: Vec::new(),
            failed: Vec::new(),
            frames: Vec::new(),
        }
    }

    /// `Matcher.reset()`.
    pub(super) fn reset(&mut self) {
        self.first = -1;
        self.last = 0;
        self.old_last = -1;
        self.groups.fill(-1);
        self.locals.fill(-1);
    }

    /// `Matcher.search(int)`: the leftmost match from `from` on.
    pub(super) fn search(&mut self, program: &Program, text: &[u16], from: usize) -> bool {
        self.start(program, from, false);
        let found = self.search_root(program, text, from);
        self.finish(found)
    }

    /// `Matcher.match(from, ENDANCHOR)` from the start of the input: a match
    /// of the whole of it.
    pub(super) fn match_whole(&mut self, program: &Program, text: &[u16]) -> bool {
        self.start(program, 0, true);
        let matched = self.run(program, text, program.match_root, 0);
        self.finish(matched)
    }

    fn start(&mut self, program: &Program, from: usize, anchored: bool) {
        self.locals.resize(program.local_count, -1);
        self.failed
            .resize_with(program.failed_count, Positions::default);
        self.first = from as i32;
        if self.old_last < 0 {
            self.old_last = from as i32;
        }
        self.groups.fill(-1);
        for failed in &mut self.failed {
            failed.clear();
        }
        self.anchored = anchored;
    }

    fn finish(&mut self, matched: bool) -> bool {
        if !matched {
            self.first = -1;
        }
        self.old_last = self.last;
        matched
    }

    fn search_root(&mut self, program: &Program, text: &[u16], from: usize) -> bool {
        let (min_length, supplementary, whole_pairs) = match program.root {
            Root::Begin => return self.run(program, text, program.match_root, from),
            Root::Start {
                min_length,
                supplementary,
                whole_pairs,
            } => (min_length, supplementary, whole_pairs),
        };
        // A minimum length that wrapped below zero lets Java try past the
        // end of the input, where nothing matches that the end does not.
        let guard = (text.len() as i64 - i64::from(min_length)).min(text.len() as i64);
        let mut i = from;
        while i as i64 <= guard {
            let inside_pair =
                whole_pairs && i > 0 && i < text.len() && is_low(text[i]) && is_high(text[i - 1]);
            if !inside_pair && self.run(program, text, program.match_root, i) {
                self.first = i as i32;
                self.groups[0] = self.first;
                self.groups[1] = self.last;
                return true;
            }
            if supplementary && i < text.len() && is_high(text[i]) {
                i += code_point_at(text, i).1;
            } else {
                i += 1;
            }
        }
        false
    }

    /// The bounds of a repeated group, to give back later.
    fn bounds(&self, group: Option<usize>) -> (i32, i32) {
        group.map_or((0, 0), |g| (self.groups[2 * g], self.groups[2 * g + 1]))
    }

    fn set_bounds(&mut self, group: Option<usize>, (start, end): (i32, i32)) {
        if let Some(g) = group {
            self.groups[2 * g] = start;
            self.groups[2 * g + 1] = end;
        }
    }

    /// `ops[at].match(this, i, text)`.
    fn run(&mut self, program: &Program, text: &[u16], at: u32, i: usize) -> bool {
        let next = |at: u32| program.next[at as usize];
        let to = text.len();
        let (mut at, mut i) = (at, i);
        debug_assert!(self.frames.is_empty());
        'call: loop {
            // The node `at`, at position `i`: goes on to another node, or
            // answers.
            let mut answer = match &program.ops[at as usize] {
                Op::Accept => {
                    self.last = i as i32;
                    self.groups[0] = self.first;
                    self.groups[1] = self.last;
                    true
                }
                Op::LastAccept => {
                    if self.anchored && i != to {
                        false
                    } else {
                        self.last = i as i32;
                        self.groups[0] = self.first;
                        self.groups[1] = self.last;
                        true
                    }
                }
                Op::LookBehindEnd => i as i32 == self.look_behind_to,
                Op::BodyEnd => {
                    self.last = i as i32;
                    true
                }
                Op::Pass | Op::BranchConn => {
                    at = next(at);
                    continue 'call;
                }
                Op::Char(class) => {
                    if i < to {
                        let (c, len) = code_point_at(text, i);
                        if program.classes[*class as usize].is(c) {
                            i += len;
                            at = next(at);
                            continue 'call;
                        }
                    }
                    false
                }
                Op::Units(units) => {
                    // An unpaired high surrogate of the input never equals
                    // the pattern's, whose pairs are whole.
                    if text[i..].starts_with(units) {
                        i += units.len();
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::Slice(chars, fold) => match slice_end(text, i, chars, *fold) {
                    Some(end) => {
                        i = end;
                        at = next(at);
                        continue 'call;
                    }
                    None => false,
                },
                Op::Begin => {
                    if i == 0 {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::End => {
                    if i == to {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::Caret { unix } => {
                    if at_caret(text, i, *unix) {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::Dollar { unix, multiline } => {
                    if at_dollar(text, i, *unix, *multiline) {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::LastMatch => {
                    if i as i32 == self.old_last {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::Bound { both, unicode } => {
                    if at_bound(text, i, *unicode) == *both {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::GraphemeBound => {
                    let holds = i == 0
                        || i >= to
                        || !(is_high(text[i - 1]) && is_low(text[i]))
                            && next_boundary(text, self.last as usize, to) <= i;
                    if holds {
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::LineEnding => {
                    if i < to {
                        match text[i] {
                            0x0A | 0x0B | 0x0C | 0x85 | 0x2028 | 0x2029 => {
                                i += 1;
                                at = next(at);
                                continue 'call;
                            }
                            0x0D => {
                                i += 1;
                                if text.get(i) == Some(&0x0A) {
                                    self.frames.push(Frame::ElseNext { at, i });
                                    i += 1;
                                }
                                at = next(at);
                                continue 'call;
                            }
                            _ => {}
                        }
                    }
                    false
                }
                Op::Grapheme => {
                    if i < to {
                        i = next_boundary(text, i, to);
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::Nfc(class) => {
                    let mut goes_on = None;
                    if i < to {
                        let class = &program.classes[*class as usize];
                        let end = next_boundary(text, i, to);
                        let (c, len) = code_point_at(text, i);
                        if i + len == end {
                            // One code point, taken to be in form NFC.
                            goes_on = class.is(c).then_some(end);
                        } else {
                            goes_on = nfc_end(text, i, end, class);
                            if let Some(end) = goes_on {
                                self.frames.push(Frame::Nfc { at, i, end });
                            }
                        }
                    }
                    if let Some(end) = goes_on {
                        i = end;
                        at = next(at);
                        continue 'call;
                    }
                    false
                }
                Op::BackRef(group) => match self.group_bounds(*group) {
                    Some((start, end))
                        if i + (end - start) <= to
                            && text[start..end] == text[i..i + (end - start)] =>
                    {
                        i += end - start;
                        at = next(at);
                        continue 'call;
                    }
                    _ => false,
                },
                Op::CaseInsensitiveBackRef { group, unicode } => match self.group_bounds(*group) {
                    Some((start, end))
                        if i + (end - start) <= to
                            && matches_folded(text, i, start, end - start, *unicode) =>
                    {
                        i += end - start;
                        at = next(at);
                        continue 'call;
                    }
                    _ => false,
                },
                Op::Ques { atom, kind } => {
                    let frame = match kind {
                        Ques::Greedy => Frame::QuesGreedy { at, i },
                        Ques::Lazy => {
                            self.frames.push(Frame::QuesLazy { at, i });
                            at = next(at);
                            continue 'call;
                        }
                        Ques::Possessive => Frame::QuesPossessive { at, i },
                        Ques::Independent => Frame::ThenNext { at },
                    };
                    self.frames.push(frame);
                    at = *atom;
                    continue 'call;
                }
                Op::CharGreedy { class, min } => {
                    let class = &program.classes[*class as usize];
                    let start = i;
                    let mut n = 0;
                    while i < to {
                        let (c, len) = code_point_at(text, i);
                        if !class.is(c) {
                            break;
                        }
                        i += len;
                        n += 1;
                    }
                    if n < *min {
                        false
                    } else {
                        if n > *min {
                            self.frames.push(Frame::CharGreedy { at, i, start, n });
                        }
                        at = next(at);
                        continue 'call;
                    }
                }
                Op::Curly { .. } | Op::GroupCurly { .. } => {
                    if let (Some(group), _) = repeated(program, at) {
                        let (start, end) = self.bounds(Some(group));
                        self.frames.push(Frame::Group { group, start, end });
                    }
                    (at, i) = self.repeat(program, at, i, 0);
                    continue 'call;
                }
                Op::Branch { .. } => match self.branch(program, at, i, 0) {
                    Step::Call(node, position) => {
                        (at, i) = (node, position);
                        continue 'call;
                    }
                    Step::Fail => false,
                },
                Op::GroupHead { local } => {
                    let value = std::mem::replace(&mut self.locals[*local], i as i32);
                    self.frames.push(Frame::Local {
                        local: *local,
                        value,
                    });
                    at = next(at);
                    continue 'call;
                }
                Op::GroupTail { local, group } => {
                    // Java's group 0, which its non-capturing groups write,
                    // is always written again before it is read.
                    if let Some(group) = *group {
                        let (start, end) = self.bounds(Some(group));
                        self.frames.push(Frame::Group { group, start, end });
                        self.set_bounds(Some(group), (self.locals[*local], i as i32));
                    }
                    at = next(at);
                    continue 'call;
                }
                Op::Prolog { body: node } => {
                    let Op::Loop {
                        body,
                        count,
                        min,
                        max,
                        lazy,
                        ..
                    } = &program.ops[*node as usize]
                    else {
                        unreachable!("INVARIANT: a prolog leads to its loop")
                    };
                    self.frames.push(Frame::Local {
                        local: *count,
                        value: self.locals[*count],
                    });
                    if *min <= 0 {
                        if *lazy {
                            self.frames.push(Frame::LazyLoopInit { at: *node, i });
                            at = next(*node);
                            continue 'call;
                        }
                        if *max <= 0 {
                            at = next(*node);
                            continue 'call;
                        }
                        self.frames.push(Frame::ElseNext { at: *node, i });
                    }
                    self.locals[*count] = 1;
                    at = *body;
                    continue 'call;
                }
                Op::Loop {
                    body,
                    count: local,
                    begin,
                    min,
                    max,
                    lazy,
                    failed,
                } => {
                    // An iteration that matched the empty string ends the
                    // loop, whatever its count.
                    if i as i32 > self.locals[*begin] {
                        let count = self.locals[*local];
                        if count < *min {
                            self.frames.push(Frame::Count {
                                local: *local,
                                value: count,
                            });
                            self.locals[*local] = count + 1;
                            at = *body;
                            continue 'call;
                        }
                        if *lazy {
                            self.frames.push(Frame::LazyLoopNext { at, i, count });
                        } else if count < *max
                            && !failed.is_some_and(|failed| self.failed[failed].contains(i))
                        {
                            self.frames.push(Frame::LoopBody { at, i, count });
                            self.locals[*local] = count + 1;
                            at = *body;
                            continue 'call;
                        }
                    }
                    at = next(at);
                    continue 'call;
                }
                Op::LookAhead { cond, .. } => {
                    self.frames.push(Frame::LookAhead { at, i });
                    at = *cond;
                    continue 'call;
                }
                Op::LookBehind {
                    min,
                    max,
                    supplementary,
                    ..
                } => {
                    let here = i as i32;
                    let (min, max) = if *supplementary {
                        (
                            count_chars(text, i, min.wrapping_neg()),
                            count_chars(text, i, max.wrapping_neg()),
                        )
                    } else {
                        (*min, *max)
                    };
                    let outer = std::mem::replace(&mut self.look_behind_to, here);
                    let from = here.wrapping_sub(max).max(0);
                    // A length that wrapped past the maximum `int` would start
                    // after `i`, from where no condition ends at `i`.
                    let start = here.wrapping_sub(min).min(here);
                    match self.look_behind(program, at, i, start, from, outer) {
                        Step::Call(node, position) => {
                            (at, i) = (node, position);
                            continue 'call;
                        }
                        Step::Fail => false,
                    }
                }
            };
            // The answer goes back through the callers until one goes on.
            loop {
                let Some(frame) = self.frames.pop() else {
                    return answer;
                };
                match frame {
                    Frame::Local { local, value } => self.locals[local] = value,
                    Frame::Count { local, value } => {
                        if !answer {
                            self.locals[local] = value;
                        }
                    }
                    Frame::Group { group, start, end } => {
                        if !answer {
                            self.set_bounds(Some(group), (start, end));
                        }
                    }
                    Frame::Branch {
                        at: node,
                        i: position,
                        tried,
                    } => {
                        if !answer {
                            if let Step::Call(node, position) =
                                self.branch(program, node, position, tried)
                            {
                                (at, i) = (node, position);
                                continue 'call;
                            }
                        }
                    }
                    Frame::ElseNext {
                        at: node,
                        i: position,
                    } => {
                        if !answer {
                            (at, i) = (next(node), position);
                            continue 'call;
                        }
                    }
                    Frame::ThenNext { at: node } => {
                        if answer {
                            (at, i) = (next(node), self.last as usize);
                            continue 'call;
                        }
                    }
                    Frame::QuesGreedy {
                        at: node,
                        i: position,
                    } => {
                        (at, i) = (next(node), position);
                        if answer {
                            self.frames.push(Frame::ElseNext {
                                at: node,
                                i: position,
                            });
                            i = self.last as usize;
                        }
                        continue 'call;
                    }
                    Frame::QuesLazy {
                        at: node,
                        i: position,
                    } => {
                        if !answer {
                            let Op::Ques { atom, .. } = &program.ops[node as usize] else {
                                unreachable!("INVARIANT: the frame's node is a `Ques`")
                            };
                            self.frames.push(Frame::ThenNext { at: node });
                            (at, i) = (*atom, position);
                            continue 'call;
                        }
                    }
                    Frame::QuesPossessive {
                        at: node,
                        i: position,
                    } => {
                        at = next(node);
                        i = if answer { self.last as usize } else { position };
                        continue 'call;
                    }
                    Frame::CharGreedy {
                        at: node,
                        i: position,
                        start,
                        n,
                    } => {
                        if !answer {
                            let Op::CharGreedy { min, .. } = &program.ops[node as usize] else {
                                unreachable!("INVARIANT: the frame's node is a `CharGreedy`")
                            };
                            // One character less.
                            i = (position - code_point_before(text, position).1).max(start);
                            if n - 1 > *min {
                                self.frames.push(Frame::CharGreedy {
                                    at: node,
                                    i,
                                    start,
                                    n: n - 1,
                                });
                            }
                            at = next(node);
                            continue 'call;
                        }
                    }
                    Frame::Minimum {
                        at: node,
                        i: position,
                        n,
                    } => {
                        if answer {
                            let (group, _) = repeated(program, node);
                            self.set_bounds(group, (position as i32, self.last));
                            let end = self.last as usize;
                            // A second empty iteration starts from the state
                            // it leaves, when nothing reads the groups, and
                            // so do all that follow: Java runs them, to the
                            // same effect.
                            let settled = n > 0 && end == position && !program.has_group_ref;
                            let n = if settled {
                                minimum(program, node)
                            } else {
                                n + 1
                            };
                            (at, i) = self.repeat(program, node, end, n);
                            continue 'call;
                        }
                    }
                    Frame::GreedyFirst {
                        at: node,
                        i: position,
                        n,
                        saved,
                    } => {
                        let step = if answer {
                            self.last as usize - position
                        } else {
                            0
                        };
                        if step == 0 {
                            // No iteration, or an empty one, which the group
                            // does not keep.
                            (at, i) = (next(node), position);
                            continue 'call;
                        }
                        let greedy = Greedy {
                            at: node,
                            i: position + step,
                            step,
                            n: n + 1,
                            min: n,
                            saved,
                        };
                        (at, i) = self.greedy_more(program, greedy);
                        continue 'call;
                    }
                    Frame::GreedyMore(greedy) => {
                        (at, i) = if !answer {
                            self.greedy_next(program, greedy)
                        } else if greedy.i + greedy.step != self.last as usize {
                            // An iteration of another length: the rest is
                            // matched by itself first. `GroupCurly` matches
                            // the iteration again.
                            self.frames.push(Frame::GreedyNested(greedy));
                            if matches!(program.ops[greedy.at as usize], Op::GroupCurly { .. }) {
                                self.greedy(program, greedy.at, greedy.i, greedy.n)
                            } else {
                                self.greedy(program, greedy.at, self.last as usize, greedy.n + 1)
                            }
                        } else {
                            self.greedy_more(
                                program,
                                Greedy {
                                    i: greedy.i + greedy.step,
                                    n: greedy.n + 1,
                                    ..greedy
                                },
                            )
                        };
                        continue 'call;
                    }
                    Frame::GreedyNested(greedy) => {
                        if !answer {
                            (at, i) = self.greedy_next(program, greedy);
                            continue 'call;
                        }
                    }
                    Frame::GreedyNext(greedy) => {
                        let (group, _) = repeated(program, greedy.at);
                        let (end, step) = (greedy.i as i32, greedy.step as i32);
                        if answer {
                            // Java writes the group again once the rest has
                            // matched, over what an outer loop's later
                            // iterations captured.
                            self.set_bounds(group, (end - step, end));
                        } else {
                            // One iteration less. The start is that of an
                            // iteration of the same length, even when that
                            // lies before the first.
                            let end = end - step;
                            self.set_bounds(group, (end - step, end));
                            (at, i) = self.greedy_next(
                                program,
                                Greedy {
                                    i: greedy.i - greedy.step,
                                    n: greedy.n - 1,
                                    ..greedy
                                },
                            );
                            continue 'call;
                        }
                    }
                    Frame::LazyNext {
                        at: node,
                        i: position,
                        n,
                    } => {
                        let (_, max) = repeated(program, node);
                        if !answer && n < max {
                            self.frames.push(Frame::LazyMore {
                                at: node,
                                i: position,
                                n,
                            });
                            (at, i) = (repeated_atom(program, node), position);
                            continue 'call;
                        }
                    }
                    Frame::LazyMore {
                        at: node,
                        i: position,
                        n,
                    } => {
                        if answer {
                            if self.last as usize == position {
                                answer = false;
                            } else {
                                let (group, _) = repeated(program, node);
                                self.set_bounds(group, (position as i32, self.last));
                                i = self.last as usize;
                                self.frames.push(Frame::LazyNext {
                                    at: node,
                                    i,
                                    n: n + 1,
                                });
                                at = next(node);
                                continue 'call;
                            }
                        }
                    }
                    Frame::Possessive {
                        at: node,
                        i: position,
                        n,
                    } => {
                        i = position;
                        if answer {
                            let (group, _) = repeated(program, node);
                            self.set_bounds(group, (position as i32, self.last));
                            i = self.last as usize;
                        }
                        (at, i) = if i == position {
                            (next(node), i)
                        } else {
                            self.possessive(program, node, i, n + 1)
                        };
                        continue 'call;
                    }
                    Frame::LoopBody {
                        at: node,
                        i: position,
                        count,
                    } => {
                        if !answer {
                            let Op::Loop {
                                count: local,
                                failed,
                                ..
                            } = &program.ops[node as usize]
                            else {
                                unreachable!("INVARIANT: the frame's node is a `Loop`")
                            };
                            self.locals[*local] = count;
                            if let Some(failed) = *failed {
                                self.failed[failed].add(position, to);
                            }
                            (at, i) = (next(node), position);
                            continue 'call;
                        }
                    }
                    Frame::LazyLoopNext {
                        at: node,
                        i: position,
                        count,
                    } => {
                        let Op::Loop {
                            body,
                            count: local,
                            max,
                            ..
                        } = &program.ops[node as usize]
                        else {
                            unreachable!("INVARIANT: the frame's node is a `Loop`")
                        };
                        if !answer && count < *max {
                            self.frames.push(Frame::Count {
                                local: *local,
                                value: count,
                            });
                            self.locals[*local] = count + 1;
                            (at, i) = (*body, position);
                            continue 'call;
                        }
                    }
                    Frame::LazyLoopInit {
                        at: node,
                        i: position,
                    } => {
                        let Op::Loop {
                            body,
                            count: local,
                            max,
                            ..
                        } = &program.ops[node as usize]
                        else {
                            unreachable!("INVARIANT: the frame's node is a `Loop`")
                        };
                        if !answer && 0 < *max {
                            self.locals[*local] = 1;
                            (at, i) = (*body, position);
                            continue 'call;
                        }
                    }
                    Frame::LookAhead {
                        at: node,
                        i: position,
                    } => {
                        let Op::LookAhead { negative, .. } = &program.ops[node as usize] else {
                            unreachable!("INVARIANT: the frame's node is a `LookAhead`")
                        };
                        if answer != *negative {
                            (at, i) = (next(node), position);
                            continue 'call;
                        }
                        answer = false;
                    }
                    Frame::LookBehind {
                        at: node,
                        i: position,
                        start,
                        from,
                        outer,
                    } => {
                        let Op::LookBehind {
                            negative,
                            supplementary,
                            ..
                        } = &program.ops[node as usize]
                        else {
                            unreachable!("INVARIANT: the frame's node is a `LookBehind`")
                        };
                        let step = if answer {
                            self.look_behind_to = outer;
                            if *negative {
                                Step::Fail
                            } else {
                                Step::Call(next(node), position)
                            }
                        } else {
                            let back = if *supplementary && start > from {
                                count_chars(text, start as usize, -1)
                            } else {
                                1
                            };
                            self.look_behind(program, node, position, start - back, from, outer)
                        };
                        match step {
                            Step::Call(node, position) => {
                                (at, i) = (node, position);
                                continue 'call;
                            }
                            Step::Fail => answer = false,
                        }
                    }
                    Frame::Nfc {
                        at: node,
                        i: position,
                        end,
                    } => {
                        if !answer {
                            let Op::Nfc(class) = &program.ops[node as usize] else {
                                unreachable!("INVARIANT: the frame's node is an `Nfc`")
                            };
                            let class = &program.classes[*class as usize];
                            let end = end - code_point_before(text, end).1;
                            if let Some(end) = nfc_end(text, position, end, class) {
                                self.frames.push(Frame::Nfc {
                                    at: node,
                                    i: position,
                                    end,
                                });
                                (at, i) = (next(node), end);
                                continue 'call;
                            }
                        }
                    }
                }
            }
        }
    }

    /// The bounds of a group a back reference names; `None` when the group is
    /// not set, or the pattern does not have it, and the reference fails.
    fn group_bounds(&self, group: usize) -> Option<(usize, usize)> {
        let start = *self.groups.get(2 * group)?;
        let end = self.groups[2 * group + 1];
        (start >= 0).then_some((start as usize, end as usize))
    }

    /// The alternatives of a `Branch` from number `tried` on.
    fn branch(&mut self, program: &Program, at: u32, i: usize, tried: usize) -> Step {
        let Op::Branch { atoms, conn } = &program.ops[at as usize] else {
            unreachable!("INVARIANT: the frame's node is a `Branch`")
        };
        let Some(atom) = atoms.get(tried) else {
            return Step::Fail;
        };
        if tried + 1 < atoms.len() {
            self.frames.push(Frame::Branch {
                at,
                i,
                tried: tried + 1,
            });
        }
        Step::Call(atom.unwrap_or(program.next[*conn as usize]), i)
    }

    /// `Curly.match` and `GroupCurly.match` once `n` iterations of the
    /// minimum have matched.
    fn repeat(&mut self, program: &Program, at: u32, i: usize, n: i32) -> (u32, usize) {
        let (Op::Curly {
            atom, min, greed, ..
        }
        | Op::GroupCurly {
            atom, min, greed, ..
        }) = &program.ops[at as usize]
        else {
            unreachable!("INVARIANT: the frame's node is a `Curly` or a `GroupCurly`")
        };
        if n < *min {
            self.frames.push(Frame::Minimum { at, i, n });
            return (*atom, i);
        }
        match greed {
            Greed::Greedy => self.greedy(program, at, i, n),
            Greed::Lazy => {
                self.frames.push(Frame::LazyNext { at, i, n });
                (program.next[at as usize], i)
            }
            Greed::Possessive => self.possessive(program, at, i, n),
        }
    }

    /// `match0`: as many iterations as match, from `n` on.
    fn greedy(&mut self, program: &Program, at: u32, i: usize, n: i32) -> (u32, usize) {
        let (group, max) = repeated(program, at);
        if n >= max {
            return (program.next[at as usize], i);
        }
        let saved = self.bounds(group);
        self.frames.push(Frame::GreedyFirst { at, i, n, saved });
        (repeated_atom(program, at), i)
    }

    /// `match0` after an iteration that ended at `greedy.i`: another one, or
    /// the rest of the pattern at the maximum.
    fn greedy_more(&mut self, program: &Program, greedy: Greedy) -> (u32, usize) {
        let (group, max) = repeated(program, greedy.at);
        let end = greedy.i as i32;
        self.set_bounds(group, (end - greedy.step as i32, end));
        if greedy.n < max {
            self.frames.push(Frame::GreedyMore(greedy));
            return (repeated_atom(program, greedy.at), greedy.i);
        }
        self.greedy_next(program, greedy)
    }

    /// `match0` backing off: the rest of the pattern after `greedy.n`
    /// iterations. At the minimum the group has the bounds it had there, and
    /// no iteration is left to give back.
    fn greedy_next(&mut self, program: &Program, greedy: Greedy) -> (u32, usize) {
        if greedy.n > greedy.min {
            self.frames.push(Frame::GreedyNext(greedy));
        } else {
            let (group, _) = repeated(program, greedy.at);
            self.set_bounds(group, greedy.saved);
        }
        (program.next[greedy.at as usize], greedy.i)
    }

    /// `match2`: one more iteration after `n`, or the rest of the pattern.
    fn possessive(&mut self, program: &Program, at: u32, i: usize, n: i32) -> (u32, usize) {
        if n < repeated(program, at).1 {
            self.frames.push(Frame::Possessive { at, i, n });
            (repeated_atom(program, at), i)
        } else {
            (program.next[at as usize], i)
        }
    }

    /// The condition of a look-behind from `start`, or, below `from`, what a
    /// condition that matched nowhere leads to.
    fn look_behind(
        &mut self,
        program: &Program,
        at: u32,
        i: usize,
        start: i32,
        from: i32,
        outer: i32,
    ) -> Step {
        let Op::LookBehind { cond, negative, .. } = &program.ops[at as usize] else {
            unreachable!("INVARIANT: the frame's node is a `LookBehind`")
        };
        if start >= from {
            self.frames.push(Frame::LookBehind {
                at,
                i,
                start,
                from,
                outer,
            });
            return Step::Call(*cond, start as usize);
        }
        self.look_behind_to = outer;
        if *negative {
            Step::Call(program.next[at as usize], i)
        } else {
            Step::Fail
        }
    }
}

/// What a node does next: match a node at a position, or fail.
enum Step {
    Call(u32, usize),
    Fail,
}

/// The group and the maximum of a `Curly` or a `GroupCurly`.
fn repeated(program: &Program, at: u32) -> (Option<usize>, i32) {
    match &program.ops[at as usize] {
        Op::GroupCurly { group, max, .. } => (*group, *max),
        Op::Curly { max, .. } => (None, *max),
        _ => unreachable!("INVARIANT: the node is a `Curly` or a `GroupCurly`"),
    }
}

/// The minimum of a `Curly` or a `GroupCurly`.
fn minimum(program: &Program, at: u32) -> i32 {
    match &program.ops[at as usize] {
        Op::GroupCurly { min, .. } | Op::Curly { min, .. } => *min,
        _ => unreachable!("INVARIANT: the node is a `Curly` or a `GroupCurly`"),
    }
}

/// The repeated node of a `Curly` or a `GroupCurly`.
fn repeated_atom(program: &Program, at: u32) -> u32 {
    match &program.ops[at as usize] {
        Op::GroupCurly { atom, .. } | Op::Curly { atom, .. } => *atom,
        _ => unreachable!("INVARIANT: the node is a `Curly` or a `GroupCurly`"),
    }
}

/// `Character.toLowerCase(Character.toUpperCase(c))`.
fn fold(c: u32) -> u32 {
    if c < 0x80 {
        ascii_to_lower(c)
    } else {
        to_lower(to_upper(c))
    }
}

/// The end of the slice `chars`, itself folded, at `i`.
fn slice_end(text: &[u16], i: usize, chars: &[u32], mode: Fold) -> Option<usize> {
    let mut at = i;
    for &wanted in chars {
        if at >= text.len() {
            return None;
        }
        let (c, len) = code_point_at(text, at);
        let equal = c == wanted
            || match mode {
                Fold::None => false,
                Fold::Ascii => wanted == ascii_to_lower(c),
                Fold::Unicode => wanted == fold(c),
            };
        if !equal {
            return None;
        }
        at += len;
    }
    Some(at)
}

/// `CIBackRef`: whether the `size` units at `i` equal those at `group`, by
/// code point and folded.
fn matches_folded(text: &[u16], i: usize, group: usize, size: usize, unicode: bool) -> bool {
    let (mut x, mut y) = (i, group);
    // Java counts the group's units and takes one off for each pair met.
    let mut left = size;
    while left > 0 {
        if x >= text.len() || y >= text.len() {
            return false;
        }
        let ((c1, len1), (c2, len2)) = (code_point_at(text, x), code_point_at(text, y));
        if c1 != c2 {
            let equal = if unicode {
                let (upper1, upper2) = (to_upper(c1), to_upper(c2));
                upper1 == upper2 || to_lower(upper1) == to_lower(upper2)
            } else {
                ascii_to_lower(c1) == ascii_to_lower(c2)
            };
            if !equal {
                return false;
            }
        }
        x += len1;
        y += len2;
        left = left.saturating_sub(len1);
    }
    true
}

fn is_line_terminator(unit: u16) -> bool {
    matches!(unit, 0x0A | 0x0D | 0x85 | 0x2028 | 0x2029)
}

/// `Caret` and `UnixCaret`: after a line terminator, never at the end of the
/// input, nor between `\r` and `\n`.
fn at_caret(text: &[u16], i: usize, unix: bool) -> bool {
    if i == text.len() {
        return false;
    }
    if i == 0 {
        return true;
    }
    let before = text[i - 1];
    if unix {
        return before == 0x0A;
    }
    is_line_terminator(before) && !(before == 0x0D && text[i] == 0x0A)
}

/// `Dollar` and `UnixDollar`.
fn at_dollar(text: &[u16], i: usize, unix: bool, multiline: bool) -> bool {
    let to = text.len();
    if i == to {
        return true;
    }
    let unit = text[i];
    if unix {
        return unit == 0x0A && (multiline || i + 1 == to);
    }
    if !is_line_terminator(unit) || unit == 0x0A && i > 0 && text[i - 1] == 0x0D {
        return false;
    }
    multiline || i + 1 == to || i + 2 == to && unit == 0x0D && text[i + 1] == 0x0A
}

/// The classes `Bound` reads.
struct BoundClasses {
    unicode_word: CharClass,
    /// `Character.getType(c) == NON_SPACING_MARK`.
    mark: std::sync::Arc<Property>,
    /// `Character.isLetterOrDigit`.
    base: std::sync::Arc<Property>,
}

static BOUND: LazyLock<BoundClasses> = LazyLock::new(|| BoundClasses {
    unicode_word: CharClass::of(&word(true), &[]),
    mark: Property::of(r"[\p{gc=Mn}]"),
    base: Property::of(r"[\p{gc=L}\p{gc=Nd}]"),
});

/// `Bound.check`: whether exactly one side of `i` is a word character, or a
/// non-spacing mark after a letter or digit.
fn at_bound(text: &[u16], i: usize, unicode: bool) -> bool {
    let is_word = |c: u32, x: usize| {
        if c < 0x80 {
            // No ASCII character is a mark, and both kinds of `\w` hold the
            // same ones.
            return matches!(c as u8, b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'_');
        }
        let classes = &*BOUND;
        unicode && classes.unicode_word.is(c) || classes.mark.is(c) && has_base(classes, text, x)
    };
    let left = i > 0 && is_word(code_point_before(text, i).0, i - 1);
    let right = i < text.len() && is_word(code_point_at(text, i).0, i);
    left != right
}

/// `Pattern.hasBaseCharacter`: a letter or digit before a run of non-spacing
/// marks that ends at `x`, looked for one unit at a time.
fn has_base(classes: &BoundClasses, text: &[u16], x: usize) -> bool {
    for x in (0..=x).rev() {
        let c = code_point_at(text, x).0;
        if classes.base.is(c) {
            return true;
        }
        if !classes.mark.is(c) {
            return false;
        }
    }
    false
}

/// The longest prefix of the cluster `text[i..end]`, of more than one code
/// point, whose NFC form is one code point of `class`, by its end:
/// `NFCCharProperty`'s loop.
fn nfc_end(text: &[u16], i: usize, end: usize, class: &CharClass) -> Option<usize> {
    let first = code_point_at(text, i).1;
    let mut end = end;
    while i + first < end {
        if let [c] = nfc(&code_points(&text[i..end]))[..] {
            if class.is(c) {
                return Some(end);
            }
        }
        end -= code_point_before(text, end).1;
    }
    None
}

/// `Pattern.countChars(CharSequence, int, int)`: how many units `length` code
/// points span from `index` on, or before it when `length` is negative.
fn count_chars(text: &[u16], index: usize, length: i32) -> i32 {
    let mut x = index;
    if length >= 0 {
        let mut left = length;
        while x < text.len() && left > 0 {
            x += code_point_at(text, x).1;
            left -= 1;
        }
        return (x - index) as i32;
    }
    let mut left = length.wrapping_neg();
    while x > 0 && left > 0 {
        x -= code_point_before(text, x).1;
        left -= 1;
    }
    (index - x) as i32
}
