//! Stateful property tests for Kanata, using `proptest-state-machine`.
//!
//! This file is growing from a zippychord-only PBT into a general harness that
//! hosts one feature module per Kanata construct. It currently holds three
//! state machines plus a shared invariant catalog:
//!
//! - `zippychord_state_machine` (`KanataRef`/`KanataModel`/`Sut`) — the COUPLED
//!   model. The reference generates a config + chord dictionary AND a layout with
//!   optional tap-hold keys, then a transition stream; the SUT is a real `Kanata`.
//!   The oracle is split: a `ChordExpansion` transition *carries which chord it
//!   activates* (expansion known by construction), while the reference supplies
//!   only *placement* (fresh append / followup replace / disabled passthrough)
//!   from coarse engine state. A tap-hold key's resolved tap/hold output feeds the
//!   SAME zippy enable-state + visible buffer (`type_literal`) — the cross-cutting
//!   coupling. The reference deliberately does NOT reimplement the keystroke-level
//!   eager/overlap/backspace accounting NOR the tap-hold-vs-deadline arbitration —
//!   that is the code under test — so those bugs surface as a mismatch. (This is
//!   how the common-prefix backspace under-count bug was found.) The config also
//!   varies `suppress-space not-first-def-key`: the trailing smart space is then a
//!   pure function of the (already shuffled) press order vs the chord's first
//!   definition key, so the placement oracle predicts it exactly. (The `(key X)`
//!   suppress mode is a held flag orthogonal to press order — deferred here,
//!   covered by the deterministic sim tests.) Observable: net visible text.
//! - `taphold_state_machine` (`ThRef`/`ThModel`/`ThSut`) — tap-hold in ISOLATION,
//!   a pure construction oracle on the lower-level **event stream** (`event_seq`),
//!   with tap output ≠ input. Kept as a fast/isolated slice because it provides an
//!   observable and a coverage region (tap≠self) the coupled net-text model cannot.
//! - `interaction_taphold_zippy_order_independent` — the chord×tap-hold overlap
//!   (a key that is both), judged by a metamorphic determinism oracle. GREEN since
//!   the press-order bug was fixed (zippychord freezes its chord deadline while the
//!   layout is still deferring a tap-hold decision; see `zchd_tick`). The coupled
//!   model does NOT generate this overlap (chord keys and tap-hold inputs are
//!   disjoint alphabets).
//!
//! Coverage / deferred dimensions and the oracle/decomposition design are tracked
//! in ZIPPY_PBT_NOTES.md.

use crate::oskbd::{KeyEvent, KeyValue};
use crate::tests::cfg_parse_guard;
use crate::{Kanata, str_to_oscode};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::{
    ReferenceStateMachine, StateMachineTest, prop_state_machine_persisted,
};
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;
use std::sync::MutexGuard;

// Letters that participate in chords (small alphabet => frequent overlaps).
const INPUT_ALPHA: &[char] = &['a', 'b', 'c', 'd'];
// Letters used for literal (non-chord) typing — disjoint from INPUT_ALPHA so a
// literal press is always "Neither" (disables zippy), never a chord subset.
const NONCHORD_ALPHA: &[char] = &['u', 'v', 'w', 'x', 'y', 'z'];
// Punctuation chars in zippychord's default smart-space-punctuation set that the SM
// generates as literals (to exercise smart-space `full` auto-erase). Only `.` for now
// — the one whose output key-name (`Dot`) `key_to_char`/`net_text` decode; `,`/`;`
// are deferred pending their output-name decode. Disjoint from chord (a–d), free, and
// tap-hold (u–z) alphabets, so they cannot form a chord or be a tap-hold input.
const SMART_SPACE_PUNCT: &[char] = &['.'];

/// Which parse wins when both consume every pressed key, the case the orphan rule
/// cannot separate. Set to the followup, matching what the implementation does today,
/// so the orphan-rule red set stays about orphans alone. ZIP.6 settles it.
const BOTH_ORPHAN_FREE_PREFERS_FOLLOWUP: bool = true;

/// Whether the state machine demands Martin's orphan-free parse preference: it gates
/// generation of the rolled succession that makes the rule observable, and the model
/// predicts the orphan-free parse for it. Off until the mechanism lands (ZIP.5), which
/// leaves the state machine exactly as it was before the rule existed. Turning it on
/// reds `zippychord_state_machine` on the counterexample recorded in ZIPPY_PBT_NOTES.md.
const ZIP4_ORPHAN_PREFERENCE_ENFORCED: bool = true;

fn is_smart_space_punct(c: char) -> bool {
    SMART_SPACE_PUNCT.contains(&c)
}
// Alphabet for free typing. Intentionally INCLUDES chord-participating keys
// (a-d) and space so that free typing can incidentally trigger chord
// activations — which the naive "literal append" oracle mispredicts. The PBT is
// meant to discover that; see ZIPPY_PBT_NOTES.md.
const FREE_ALPHA: &[char] = &['a', 'b', 'c', 'd', ' ', 'u', 'v', 'w'];

// Timer DEFAULTS. The SM now *generates* the timers per config (see `arb_cfg`); these
// constants are the deserialization defaults for older seeds and the fixed values the
// deterministic reference-test helper uses. `wait` (idle-reactivate-time) is large so
// the WaitEnable countdown only crosses on an explicit "full" Idle, never mid-hold;
// the initial vs followup chord deadlines are generated independently so their
// divergence is exercised rather than assumed equal.
const WAIT: u16 = 500;
const DEADLINE: u16 = 50;
// Max per-event timing gaps for a ChordExpansion gesture. The largest chord is
// INPUT_ALPHA (4) plus a leading space (5 keys), so the worst-case cumulative
// span of a press or release phase is 5 * (GAP_MAX + 1 processing tick), which
// must stay below DEADLINE so the chord is guaranteed to form. 6 => 35 < 50.
const PRESS_GAP_MAX: u16 = 6;
const RELEASE_GAP_MAX: u16 = 6;

// ---------------------------------------------------------------------------
// Dictionary model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[allow(dead_code)] // Backspace deferred (see ZIPPY_PBT_NOTES.md)
enum OutItem {
    Char(char), // already-cased net visible char (e.g. 'a', 'A', ' ')
    Backspace,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Child {
    // A followup component is symmetric with a root: an optional leading space
    // plus a multi-key set drawn from INPUT_ALPHA (e.g. `vb ig` -> `vibing`). The
    // parser only ever treats a space as the *first* key of a component (it strips
    // a leading space then ends the component at the next space), written in the
    // TSV as a double space — the ` w  a` -> `(space w),(space a)` Washington case.
    // `default` so older persisted seeds (single-key, no lead space) deserialize.
    #[serde(default)]
    lead_space: bool,
    keys: BTreeSet<char>,
    out: Vec<OutItem>,
    followups: Vec<Child>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Root {
    lead_space: bool,
    keys: BTreeSet<char>,
    out: Vec<OutItem>,
    followups: Vec<Child>,
}

#[derive(Clone, Debug, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SmartSpace {
    None,
    AddOnly,
    Full,
}

/// `suppress-space` config, modelled for the PBT.
///
/// Only the press-order mode (`not-first-def-key`) is generated here: it is a
/// pure function of press order + dictionary, which this harness already varies
/// (`prop_shuffle`), so the placement oracle stays exact. The `(key X)` mode is
/// a held-flag orthogonal to press order and is covered by the deterministic sim
/// tests instead (threading an extra held key through every gesture would be
/// invasive for little marginal coverage). Deferred dimension; see
/// ZIPPY_PBT_NOTES.md.
#[derive(Clone, Debug, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
enum SuppressSpace {
    #[default]
    None,
    NotFirstDefKey,
}

// Defaults for the generated timers — chosen so older persisted seeds (which lack
// these fields) deserialize to the previously-fixed behaviour.
fn default_chord_deadline() -> u16 {
    DEADLINE
}
fn default_followup_deadline() -> u16 {
    DEADLINE
}
fn default_wait() -> u16 {
    WAIT
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ModelCfg {
    smart_space: SmartSpace,
    // `default` so older persisted seeds (no suppress_space) still deserialize.
    #[serde(default)]
    suppress_space: SuppressSpace,
    // Generated timers (dimension lift: stop forcing the timers equal/fixed). The
    // initial and followup chord deadlines are generated *independently* so the
    // deadline arithmetic — and the followup-vs-initial divergence — is exercised
    // rather than assumed. `idle-reactivate-time` (wait) is generated too, kept
    // above the tap-hold settle (250ms) so a tap can't re-enable zippy mid-gesture.
    #[serde(default = "default_chord_deadline")]
    chord_deadline: u16,
    #[serde(default = "default_followup_deadline")]
    followup_deadline: u16,
    #[serde(default = "default_wait")]
    wait: u16,
    /// `chord-min-overlap`. Chord gestures are held until they reach it, so it never
    /// changes the predicted text.
    #[serde(default)]
    min_overlap: Option<u8>,
}

// ---------------------------------------------------------------------------
// Reference state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Enabled {
    Enabled,
    WaitEnable,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct KanataModel {
    cfg: ModelCfg,
    roots: Vec<Root>,
    // Tap-hold keys in the layout (coupled feature). Their resolved output feeds
    // the SAME zippy engine state below — the cross-cutting coupling. `default`
    // so older persisted seeds (no tap-hold) still deserialize as empty.
    #[serde(default)]
    taphold: Vec<ThKey>,
    // dynamic coarse engine state:
    enabled: Enabled,
    until_enabled: u16,
    visible: Vec<char>,
    prioritized: Option<Vec<Child>>,
    last_act_len: usize, // visible chars the last activation owns at the tail
    smart_space_sent: bool,
    // Followup-deadline budget (dimension 12). `Some(ticks)` exactly when a
    // followup is pending: armed to the followup deadline (= DEADLINE, since the SM
    // never sets `followup-chord-deadline`) when `prioritized` becomes `Some`, and
    // counted down by `Idle`. On reaching 0 the followup is cancelled but zippy
    // stays Enabled — the cleared-but-enabled state. `default` so older persisted
    // seeds still deserialize. Kept in lockstep with `prioritized.is_some()`.
    #[serde(default)]
    followup_until_clear: Option<u16>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Target {
    Root(usize),
    Followup(usize),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum KeyAction {
    Press(char),
    Release(char),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum KanataTransition {
    /// A gesture that activates `target`. The keystrokes are a granular timed
    /// stream: each `(delay_ms, action)` ticks `delay_ms` *before* applying the
    /// action. The generator is "smart" — it emits every target key as a press
    /// (in arbitrary order, with arbitrary inter-press timing that stays inside
    /// the chord deadline) *before* any release, so all keys are simultaneously
    /// held when the last press lands and the target chord is guaranteed to fire.
    /// That keeps the oracle exact (the activation is known by construction) while
    /// still exercising the timing/ordering-dependent eager-activation paths where
    /// the backspace accounting bugs live.
    ChordExpansion {
        target: Target,
        events: Vec<(u16, KeyAction)>,
    },
    /// A rolled succession inside the followup window: the pending followup's
    /// keys are pressed and then, before any release, the remaining keys of a root
    /// chord that contains them. Both readings are admissible parses of the same
    /// keystrokes; `rolled_parse_prefers_root` decides which one the output must
    /// correspond to.
    OrphanFreeRoll {
        followup: usize,
        root: usize,
        events: Vec<(u16, KeyAction)>,
    },
    Literal {
        key: char,
    },
    /// Tap the `i`th tap-hold key (release before the hold timeout). Its tap
    /// output is a non-chord key, so — like a `Literal` — it types that char and
    /// disables zippy. Exercises the layout→zippy coupling.
    TapHoldTap(usize),
    /// Hold the `i`th tap-hold key past the hold timeout. Emits its hold output
    /// (also a non-chord key) and disables zippy.
    TapHoldHold(usize),
    Idle {
        ms: u16,
    },
    /// Tap Backspace, erasing the last visible char. Zippy ignores it for chording,
    /// but it is still an edit: the trailing smart space is gone and a pending
    /// followup is cancelled, so the edited word stays as it is.
    Backspace,
    /// Free typing: hold an arbitrary set of keys (press order / release order
    /// shuffled), NOT targeted to any chord. The reference predicts naive literal
    /// append (treats them as ordinary keystrokes).
    FreeType {
        press: Vec<char>,
        release: Vec<char>,
    },
}

impl KanataTransition {
    /// Keys pressed by a `ChordExpansion`, in press order.
    fn press_order(events: &[(u16, KeyAction)]) -> Vec<char> {
        events
            .iter()
            .filter_map(|(_, a)| match a {
                KeyAction::Press(c) => Some(*c),
                KeyAction::Release(_) => None,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Serialization to a zippy config + chord file
// ---------------------------------------------------------------------------

fn out_to_tsv(out: &[OutItem]) -> String {
    out.iter()
        .map(|i| match i {
            OutItem::Char(c) => *c,
            OutItem::Backspace => '⌫',
        })
        .collect()
}

impl KanataModel {
    fn cfg_string(&self) -> String {
        let ss = match self.cfg.smart_space {
            SmartSpace::None => "none",
            SmartSpace::AddOnly => "add-space-only",
            SmartSpace::Full => "full",
        };
        let suppress = match self.cfg.suppress_space {
            SuppressSpace::None => String::new(),
            SuppressSpace::NotFirstDefKey => " suppress-space not-first-def-key".to_string(),
        };
        // Tap-hold keys join the layout; chord keys remain unmapped passthrough
        // (zippychord reads the layout's output). tap output = the key itself so a
        // tap is an ordinary keystroke; hold output is a distinct non-chord key.
        let mut src = String::from("lalt");
        let mut lay = String::from("lalt");
        for k in &self.taphold {
            src.push(' ');
            src.push(k.input);
            lay.push_str(&format!(
                " (tap-hold {TH_TAP_TIMEOUT} {TH_HOLD_TIMEOUT} {} {})",
                k.tap_out, k.hold_out
            ));
        }
        let overlap = self
            .cfg
            .min_overlap
            .map_or(String::new(), |p| format!(" chord-min-overlap {p}"));
        format!(
            "(defsrc {src})(deflayer base {lay})(defzippy file \
             on-first-press-chord-deadline {} followup-chord-deadline {} \
             idle-reactivate-time {} smart-space {ss}{suppress}{overlap})",
            self.cfg.chord_deadline, self.cfg.followup_deadline, self.cfg.wait
        )
    }

    fn tsv(&self) -> String {
        let mut lines = Vec::new();
        for r in &self.roots {
            let input: String = {
                let mut s = String::new();
                if r.lead_space {
                    s.push(' ');
                }
                s.extend(r.keys.iter());
                s
            };
            lines.push(format!("{input}\t{}", out_to_tsv(&r.out)));
            emit_children(&r.followups, &input, &mut lines);
        }
        format!("\n{}\n", lines.join("\n"))
    }
}

/// Union of every key used by any chord (root keys + leading space + all
/// followup keys, recursively). Free typing must avoid all of these.
fn chord_keys(roots: &[Root]) -> BTreeSet<char> {
    fn collect(children: &[Child], s: &mut BTreeSet<char>) {
        for c in children {
            s.extend(c.keys.iter().copied());
            if c.lead_space {
                s.insert(' ');
            }
            collect(&c.followups, s);
        }
    }
    let mut s = BTreeSet::new();
    for r in roots {
        s.extend(r.keys.iter().copied());
        if r.lead_space {
            s.insert(' ');
        }
        collect(&r.followups, &mut s);
    }
    s
}

/// Full chord key-set of a followup component: its keys plus the leading space.
fn child_chord(c: &Child) -> BTreeSet<char> {
    let mut k = c.keys.clone();
    if c.lead_space {
        k.insert(' ');
    }
    k
}

/// Full chord key-set of a root: its keys plus the leading space.
fn root_chord(r: &Root) -> BTreeSet<char> {
    let mut k = r.keys.clone();
    if r.lead_space {
        k.insert(' ');
    }
    k
}

/// Proper, non-empty subsets of `set` (excludes the empty set and `set` itself).
fn proper_subsets(set: &BTreeSet<char>) -> Vec<BTreeSet<char>> {
    let elems: Vec<char> = set.iter().copied().collect();
    let n = elems.len();
    let full = (1u32 << n) - 1;
    (1..full)
        .map(|mask| {
            (0..n)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| elems[i])
                .collect()
        })
        .collect()
}

/// Drop followups the placement oracle cannot model. A multi-key followup is
/// pressed key-by-key (in shuffled order), so its formation transiently *holds*
/// every proper subset of its keys. If such a subset exactly matches a sibling
/// followup or a root, that chord activates eagerly mid-press — changing which
/// followups are pending (or firing a fresh root) — and the gesture no longer
/// resolves to the intended followup. The oracle assumes the target forms
/// atomically, so these cases are excluded. Single-key followups have no proper
/// subset and are always kept. (A subset that is merely a *partial* match of the
/// pending followup stays `IsSubset` and keeps accumulating — that is fine; only
/// exact matches of a smaller chord break atomic formation.) Deferred dimension;
/// see ZIPPY_PBT_NOTES.md. Runs inside the generator's `prop_map`, so it also
/// applies to every shrunk dictionary.
fn prune_unmodelable_followups(children: &mut Vec<Child>, root_chords: &[BTreeSet<char>]) {
    children.retain(|c| {
        proper_subsets(&child_chord(c))
            .into_iter()
            .all(|s| !root_chords.contains(&s))
    });
    for c in children.iter_mut() {
        prune_unmodelable_followups(&mut c.followups, root_chords);
    }
}

fn emit_children(children: &[Child], prefix: &str, lines: &mut Vec<String>) {
    for c in children {
        let keystr: String = c.keys.iter().collect();
        // One space separates components; a leading-space followup adds a second
        // (the significant space key), producing the double space the parser reads.
        let sep = if c.lead_space { "  " } else { " " };
        let input = format!("{prefix}{sep}{keystr}");
        lines.push(format!("{input}\t{}", out_to_tsv(&c.out)));
        emit_children(&c.followups, &input, lines);
    }
}

// ---------------------------------------------------------------------------
// Reference engine (the placement oracle)
// ---------------------------------------------------------------------------

fn display_len(out: &[OutItem]) -> i32 {
    out.iter()
        .map(|i| match i {
            OutItem::Char(_) => 1,
            OutItem::Backspace => -1,
        })
        .sum()
}

impl KanataModel {
    fn root_key_set(&self, i: usize) -> Option<BTreeSet<char>> {
        self.roots.get(i).map(|r| {
            let mut k = r.keys.clone();
            if r.lead_space {
                k.insert(' ');
            }
            k
        })
    }

    fn followup_key_set(&self, i: usize) -> Option<BTreeSet<char>> {
        self.prioritized.as_ref().and_then(|c| c.get(i)).map(|c| {
            let mut k = c.keys.clone();
            if c.lead_space {
                k.insert(' ');
            }
            k
        })
    }

    /// Compare the two admissible parses of a rolled succession by orphan count and
    /// report whether the root chord wins. Taking the keys as the pending followup
    /// leaves the root's remaining keys unconsumed; taking them as the root chord
    /// consumes every key. Fewest orphans wins.
    ///
    /// A tie means both parses are orphan-free, which is the case ZIP.6 must rule on;
    /// the generator excludes it so this stays a pure statement of the orphan rule.
    fn rolled_parse_prefers_root(&self, followup: usize, root: usize) -> bool {
        let f = self.followup_key_set(followup).expect("followup pending");
        let r = self.root_key_set(root).expect("root exists");
        let pressed: BTreeSet<char> = f.union(&r).copied().collect();
        let orphans_if_followup = pressed.difference(&f).count();
        let orphans_if_root = pressed.difference(&r).count();
        if orphans_if_root == orphans_if_followup {
            return !BOTH_ORPHAN_FREE_PREFERS_FOLLOWUP;
        }
        orphans_if_root < orphans_if_followup
    }

    /// Whether a (pending followup, root) pair states the orphan rule and nothing else.
    /// The followup's keys must be a strict subset of the root's, so exactly one parse
    /// is orphan-free. No third root may be a subset of the pressed keys and no sibling
    /// followup may equal them: either admits a further parse this comparison does not model.
    fn roll_pair_is_unambiguous(&self, followup: usize, root: usize) -> bool {
        let (Some(child), Some(rt)) = (
            self.prioritized.as_ref().and_then(|c| c.get(followup)),
            self.roots.get(root),
        ) else {
            return false;
        };
        // A participating space is its own dimension (the leading-space chords) and an
        // empty output has its own activation path; both change what a roll does today
        // for reasons unrelated to parse preference, so they stay out of this rule.
        if child.lead_space || rt.lead_space || child.out.is_empty() || rt.out.is_empty() {
            return false;
        }
        // A followup with its own chain link can consume the root's remaining keys too,
        // making both parses orphan-free — a ZIP.6 tie rather than a statement of the
        // orphan rule.
        if !child.followups.is_empty() {
            return false;
        }
        let (Some(f), Some(r)) = (self.followup_key_set(followup), self.root_key_set(root)) else {
            return false;
        };
        if !(f.is_subset(&r) && f.len() < r.len()) {
            return false;
        }
        let other_root = (0..self.roots.len()).filter(|i| *i != root).any(|i| {
            self.root_key_set(i)
                .is_some_and(|other| other.is_subset(&r))
        });
        let other_followup = (0..self.prioritized.as_ref().map_or(0, Vec::len))
            .filter(|i| *i != followup)
            .any(|i| self.followup_key_set(i).is_some_and(|other| other == r));
        !other_root && !other_followup
    }

    fn resolve(&self, target: &Target) -> (Vec<OutItem>, Vec<Child>, bool) {
        match target {
            Target::Root(i) => {
                let r = &self.roots[*i];
                (r.out.clone(), r.followups.clone(), false)
            }
            Target::Followup(i) => {
                let c = &self.prioritized.as_ref().unwrap()[*i];
                (c.out.clone(), c.followups.clone(), true)
            }
        }
    }

    /// First key of the target chord as written in the TSV definition: the
    /// leading space for a leading-space root, otherwise the first character
    /// (roots serialize their `BTreeSet` keys in sorted order, so the first char
    /// is the minimum — which is exactly what the parser records as the chord's
    /// first def key). Followup components are symmetric: their leading space if
    /// present, otherwise the minimum of their (sorted) keys.
    /// Mirrors `ZchChordOutput::zch_first_def_key` in the runtime.
    fn first_def_key(&self, target: &Target) -> Option<char> {
        match target {
            Target::Root(i) => self.roots.get(*i).map(|r| {
                if r.lead_space {
                    ' '
                } else {
                    *r.keys.iter().next().expect("root has >=1 key")
                }
            }),
            Target::Followup(i) => self.prioritized.as_ref().and_then(|c| c.get(*i)).map(|c| {
                if c.lead_space {
                    ' '
                } else {
                    *c.keys.iter().next().expect("followup has >=1 key")
                }
            }),
        }
    }

    fn apply_out(&mut self, out: &[OutItem]) {
        for item in out {
            match item {
                OutItem::Char(c) => self.visible.push(*c),
                OutItem::Backspace => {
                    self.visible.pop();
                }
            }
        }
    }

    /// Type one non-chord char literally: appends it and drops zippy into its
    /// post-typing disabled window. Shared by `Literal` and the tap-hold gestures
    /// (whose resolved output reaches zippy as an ordinary keystroke).
    fn type_literal(&mut self, c: char) {
        // Smart-space `full` auto-erase: a configured punctuation char typed right
        // after a full-mode activation's trailing space erases that space first
        // ("word ." -> "word."). Mirrors `zippychord.rs` (the `Sent` state + the
        // punctuation set). Only the trailing auto-space is removed; smart_space is
        // then inactive regardless.
        if self.cfg.smart_space == SmartSpace::Full
            && self.smart_space_sent
            && is_smart_space_punct(c)
            && matches!(self.visible.last(), Some(' '))
        {
            self.visible.pop();
        }
        self.smart_space_sent = false;
        self.visible.push(c);
        self.enabled = Enabled::WaitEnable;
        self.until_enabled = self.cfg.wait;
        self.prioritized = None;
        self.followup_until_clear = None;
        self.last_act_len = 0;
    }

    fn activate(
        &mut self,
        out: &[OutItem],
        followups: Vec<Child>,
        is_followup: bool,
        order_suppresses: bool,
    ) {
        if is_followup {
            // Followup replaces the prior activation's output (sitting at the tail).
            let n = self.last_act_len.min(self.visible.len());
            self.visible.truncate(self.visible.len() - n);
        }
        self.apply_out(out);
        let mut lal = display_len(out).max(0) as usize;
        // Recompute the smart-space `Sent` state from THIS activation only: the SUT
        // clears it on the activation's keystrokes and re-sets it iff this activation
        // adds a trailing space in `full` mode. Resetting here (not just in the
        // add-branch) prevents a prior `Sent` from going stale across a suppressed /
        // no-space activation and mispredicting a later punctuation auto-erase.
        self.smart_space_sent = false;
        // Smart space: add a trailing space unless output is empty or ends in
        // space/backspace — or `suppress-space` suppresses it for this press
        // order. A suppressed trailing space is identical to smart-space being
        // off: the space (and its smart_space_sent state) is simply not added.
        if self.cfg.smart_space != SmartSpace::None {
            let suppress = order_suppresses
                || out.is_empty()
                || matches!(out.last(), Some(OutItem::Backspace))
                || matches!(out.last(), Some(OutItem::Char(' ')));
            if !suppress {
                self.visible.push(' ');
                lal += 1;
                self.smart_space_sent = self.cfg.smart_space == SmartSpace::Full;
            }
        }
        self.last_act_len = lal;
        self.prioritized = if followups.is_empty() {
            None
        } else {
            Some(followups)
        };
        // Arm the followup-deadline budget exactly when a followup becomes pending
        // (dimension 12). The impl arms `ticks_until_disable = followup_deadline` on
        // the chord's final key release; the model applies the gesture atomically, so
        // the equivalent arm point is here, where `prioritized` is set.
        let fd = self.cfg.followup_deadline;
        self.followup_until_clear = self.prioritized.as_ref().map(|_| fd);
    }
}

// ---------------------------------------------------------------------------
// ReferenceStateMachine
// ---------------------------------------------------------------------------

pub struct KanataRef;

impl ReferenceStateMachine for KanataRef {
    type State = KanataModel;
    type Transition = KanataTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        (arb_cfg(), arb_roots(), arb_taphold())
            .prop_map(|(cfg, roots, taphold)| KanataModel {
                cfg,
                roots,
                taphold,
                enabled: Enabled::Enabled,
                until_enabled: 0,
                visible: vec![],
                prioritized: None,
                last_act_len: 0,
                smart_space_sent: false,
                followup_until_clear: None,
            })
            .prop_filter("must parse", |m| {
                // Generation runs outside `init_test`'s guard.
                let _guard = cfg_parse_guard();
                let mut fc = FxHashMap::default();
                fc.insert("file".to_string(), m.tsv());
                Kanata::new_from_str(&m.cfg_string(), fc).is_ok()
            })
            .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        // Build chord targets reachable from the current state.
        //
        // Deferred dimension (see ZIPPY_PBT_NOTES.md): when a followup is pending
        // we offer ONLY followup targets, not fresh roots. A fresh root pressed
        // while a followup is pending can, depending on press order, trigger the
        // pending followup mid-hold (erasing the prior word) — an order-dependent
        // corner whose intended semantics are unsettled. Excluding it keeps the
        // reference's per-transition fresh/followup placement exact.
        let mut targets: Vec<(Target, Vec<char>)> = Vec::new();
        if let Some(children) = &state.prioritized {
            for (i, c) in children.iter().enumerate() {
                let mut keys: Vec<char> = c.keys.iter().copied().collect();
                if c.lead_space {
                    keys.push(' ');
                }
                targets.push((Target::Followup(i), keys));
            }
        } else {
            for (i, r) in state.roots.iter().enumerate() {
                let mut keys: Vec<char> = r.keys.iter().copied().collect();
                if r.lead_space {
                    keys.push(' ');
                }
                targets.push((Target::Root(i), keys));
            }
        }

        let chord = proptest::sample::select(targets).prop_flat_map(|(target, keys)| {
            let n = keys.len();
            let press = Just(keys.clone()).prop_shuffle();
            let release = Just(keys).prop_shuffle();
            // Per-event timing. Presses and releases each stay well within the
            // chord deadline (DEADLINE ticks) so the full chord is guaranteed to
            // form and fire; see `ChordExpansion`'s doc comment. Bounds are sized
            // for the max chord (INPUT_ALPHA + leading space) so the cumulative
            // span of either phase cannot reach DEADLINE.
            let press_delays = prop::collection::vec(0u16..=PRESS_GAP_MAX, n);
            let release_delays = prop::collection::vec(0u16..=RELEASE_GAP_MAX, n);
            (Just(target), press, release, press_delays, release_delays).prop_map(
                move |(target, press, release, press_delays, release_delays)| {
                    let mut events = Vec::with_capacity(2 * n);
                    for (k, d) in press.into_iter().zip(press_delays) {
                        events.push((d, KeyAction::Press(k)));
                    }
                    for (i, (k, d)) in release.into_iter().zip(release_delays).enumerate() {
                        // Settle for at least one tick after the final press so the
                        // activation is processed before the first release.
                        let d = if i == 0 { d.max(1) } else { d };
                        events.push((d, KeyAction::Release(k)));
                    }
                    KanataTransition::ChordExpansion { target, events }
                },
            )
        });
        // Literal types a single plain non-chord key. It must exclude tap-hold
        // input keys: pressed via Literal's brief settle the tap-hold tap stays
        // half-resolved (only TapHoldTap settles past the hold timeout), so the
        // count diverges. Tap-hold tap output is covered by TapHoldTap instead.
        let th_inputs: BTreeSet<char> = state.taphold.iter().map(|k| k.input).collect();
        let literal_alpha: Vec<char> = NONCHORD_ALPHA
            .iter()
            .chain(SMART_SPACE_PUNCT.iter())
            .copied()
            .filter(|c| !th_inputs.contains(c))
            .collect();
        let literal = proptest::sample::select(literal_alpha)
            .prop_map(|key| KanataTransition::Literal { key });
        let idle_tiny = (1u16..=3).prop_map(|ms| KanataTransition::Idle { ms });
        // Generated `wait`: a "full" idle crosses the WaitEnable countdown in one step.
        let wait = state.cfg.wait;
        let idle_full = (wait + 20..=wait + 60).prop_map(|ms| KanataTransition::Idle { ms });
        // Dimension 12: an idle that crosses the followup deadline while a followup is
        // pending. The range floor (followup_deadline + 10) is above the deadline, and
        // proptest range strategies shrink toward the *lower* bound, so this can never
        // shrink below the deadline — it always crosses, cancelling the followup into
        // the cleared-but-enabled state without ever leaking into the "fresh root
        // pressed while a followup is still pending" corner (deferred dimension 2).
        let fd = state.cfg.followup_deadline;
        let idle_cross = (fd + 10..=fd + 60).prop_map(|ms| KanataTransition::Idle { ms });
        // The PBT discovered that free typing of chord-participating keys
        // incidentally triggers chord activations, which the naive literal oracle
        // mispredicts. So free typing must exclude every key used by any chord;
        // then no combination of free-typed keys can form a chord. It must ALSO
        // exclude tap-hold input keys: a tap-hold key DELAYS its tap output, so it
        // lands out of press order relative to a plain key in the same gesture
        // (the SUT emits e.g. `wv`, the naive oracle predicts `vw`). The
        // single-key TapHoldTap/Hold transitions cover tap-hold output instead;
        // multi-key free typing over tap-hold keys is a deferred dimension. (w is
        // never a chord or tap-hold input, so the free alphabet stays non-empty.)
        let excluded = chord_keys(&state.roots);
        let free_alpha: Vec<char> = FREE_ALPHA
            .iter()
            .copied()
            .filter(|c| !excluded.contains(c) && !th_inputs.contains(c))
            .collect();
        let free = prop::collection::btree_set(proptest::sample::select(free_alpha), 1..=3)
            .prop_flat_map(|set| {
                let keys: Vec<char> = set.into_iter().collect();
                let press = Just(keys.clone()).prop_shuffle();
                let release = Just(keys).prop_shuffle();
                (press, release)
                    .prop_map(|(press, release)| KanataTransition::FreeType { press, release })
            });

        // Tap-hold gestures, offered only when the keymap has tap-hold keys.
        // Degrades to a tiny idle when there are none so the arm is always a valid
        // strategy (the weight then just adds harmless idles).
        let taphold: BoxedStrategy<KanataTransition> = if state.taphold.is_empty() {
            (1u16..=3)
                .prop_map(|ms| KanataTransition::Idle { ms })
                .boxed()
        } else {
            let idxs: Vec<usize> = (0..state.taphold.len()).collect();
            let tap = proptest::sample::select(idxs.clone()).prop_map(KanataTransition::TapHoldTap);
            let hold = proptest::sample::select(idxs).prop_map(KanataTransition::TapHoldHold);
            prop_oneof![tap, hold].boxed()
        };

        // While a followup is pending the followup deadline is counting down (it was
        // armed when the preceding chord's keys were released). `idle_cross` advances
        // time past that deadline, which the model predicts exactly: the followup is
        // cancelled and zippy stays Enabled (the cleared-but-enabled state). The model
        // then offers fresh roots again, so the gesture after the expiry exercises the
        // delete-accounting/common-prefix bookkeeping in that region — the same family
        // the backspace under-count bug lived in. (Sub-deadline idles that keep the
        // followup pending are NOT generated: the residual-budget-vs-gesture-duration
        // and layout-pending-freeze interactions are a fidelity risk, and the
        // within-deadline "still fires" case is already pinned by the deterministic
        // `sim_zippychord_followup_fires_within_idle_deadline` test. See ZIPPY_PBT_NOTES.md.)
        // The rolled succession that makes the orphan-preference rule observable. The
        // rest of this generator cannot reach it: a fresh root is never offered while a
        // followup is pending, and `ChordExpansion` releases every key of one chord
        // before the next begins, so no key is ever held across two chords.
        // Pairs are restricted to a followup whose keys are a STRICT subset of the
        // root's, which is what makes one parse orphan-free and the other not; an equal
        // pair is the both-orphan-free case ZIP.6 must rule on and is left out.
        let mut roll_pairs: Vec<(usize, usize, Vec<char>, Vec<char>)> = Vec::new();
        if let Some(children) = state
            .prioritized
            .as_ref()
            .filter(|_| ZIP4_ORPHAN_PREFERENCE_ENFORCED)
        {
            for fi in 0..children.len() {
                let Some(f) = state.followup_key_set(fi) else {
                    continue;
                };
                for ri in 0..state.roots.len() {
                    let Some(r) = state.root_key_set(ri) else {
                        continue;
                    };
                    if state.roll_pair_is_unambiguous(fi, ri) {
                        let rest: Vec<char> = r.difference(&f).copied().collect();
                        roll_pairs.push((fi, ri, f.iter().copied().collect(), rest));
                    }
                }
            }
        }
        let roll: BoxedStrategy<KanataTransition> = if roll_pairs.is_empty() {
            (1u16..=3)
                .prop_map(|ms| KanataTransition::Idle { ms })
                .boxed()
        } else {
            proptest::sample::select(roll_pairs)
                .prop_flat_map(|(fi, ri, fkeys, rest)| {
                    let n = fkeys.len() + rest.len();
                    let all: Vec<char> = fkeys.iter().chain(rest.iter()).copied().collect();
                    let first = Just(fkeys).prop_shuffle();
                    let second = Just(rest).prop_shuffle();
                    let release = Just(all).prop_shuffle();
                    let delays = prop::collection::vec(0u16..=PRESS_GAP_MAX, n);
                    let release_delays = prop::collection::vec(0u16..=RELEASE_GAP_MAX, n);
                    (
                        Just((fi, ri)),
                        first,
                        second,
                        release,
                        delays,
                        release_delays,
                    )
                        .prop_map(
                            move |((fi, ri), first, second, release, delays, release_delays)| {
                                let mut events = Vec::with_capacity(2 * n);
                                let mut d = delays.into_iter();
                                // The followup's keys land first and stay held while the
                                // root chord's remaining keys arrive.
                                for k in first.into_iter().chain(second) {
                                    events.push((d.next().unwrap_or(1), KeyAction::Press(k)));
                                }
                                for (i, (k, delay)) in
                                    release.into_iter().zip(release_delays).enumerate()
                                {
                                    let delay = if i == 0 { delay.max(1) } else { delay };
                                    events.push((delay, KeyAction::Release(k)));
                                }
                                KanataTransition::OrphanFreeRoll {
                                    followup: fi,
                                    root: ri,
                                    events,
                                }
                            },
                        )
                })
                .boxed()
        };

        let backspace: BoxedStrategy<KanataTransition> = if state.visible.is_empty() {
            idle_tiny.clone().boxed()
        } else {
            Just(KanataTransition::Backspace).boxed()
        };
        // Smart-space erasure needs punctuation right after the state that decides it
        // (a trailing space, or one the user already erased), which a plain literal
        // reaches too rarely.
        let punct = proptest::sample::select(SMART_SPACE_PUNCT)
            .prop_map(|key| KanataTransition::Literal { key });

        if state.prioritized.is_some() {
            if state.taphold.is_empty() {
                prop_oneof![
                    4 => chord, 2 => literal, 3 => free, 2 => idle_cross, 4 => roll, 2 => backspace
                ]
                .boxed()
            } else {
                prop_oneof![
                    4 => chord, 2 => literal, 3 => free, 3 => taphold, 2 => idle_cross, 4 => roll,
                    2 => backspace
                ]
                .boxed()
            }
        } else {
            prop_oneof![
                6 => chord,
                2 => literal,
                2 => idle_tiny,
                1 => idle_full,
                3 => free,
                3 => taphold,
                4 => backspace,
                2 => punct,
            ]
            .boxed()
        }
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            KanataTransition::Idle { ms } => {
                if let Some(budget) = state.followup_until_clear {
                    // Dimension 12: a followup is pending and its deadline is counting
                    // down (armed at the preceding chord's release). An idle that
                    // crosses the deadline cancels the followup but leaves zippy
                    // Enabled — the cleared-but-enabled state, ready for a fresh root.
                    // The committed text (and its `last_act_len`) is untouched; a
                    // subsequent fresh root appends rather than replacing. (The SM
                    // only generates crossing idles here — see `transitions` — so the
                    // `else` keep-pending branch is exercised only under shrinking.)
                    let remaining = budget.saturating_sub(*ms);
                    if remaining == 0 {
                        state.prioritized = None;
                        state.followup_until_clear = None;
                    } else {
                        state.followup_until_clear = Some(remaining);
                    }
                } else if state.enabled == Enabled::WaitEnable {
                    state.until_enabled = state.until_enabled.saturating_sub(*ms);
                    if state.until_enabled == 0 {
                        state.enabled = Enabled::Enabled;
                    }
                }
            }
            KanataTransition::Literal { key } => {
                // A non-chord key: typed literally, disables zippy (-> WaitEnable
                // on release), clears any pending followups.
                state.type_literal(*key);
            }
            KanataTransition::Backspace => {
                state.visible.pop();
                state.smart_space_sent = false;
                state.prioritized = None;
                state.followup_until_clear = None;
                state.last_act_len = 0;
            }
            KanataTransition::TapHoldTap(i) => {
                // The tap-hold key resolves to its tap output (a non-chord key),
                // which reaches zippy exactly as a literal would: types the char
                // and disables zippy. This is the layout->zippy coupling.
                let c = state.taphold[*i].tap_out;
                state.type_literal(c);
            }
            KanataTransition::TapHoldHold(i) => {
                let c = state.taphold[*i].hold_out;
                state.type_literal(c);
            }
            KanataTransition::ChordExpansion { target, events } => {
                if state.enabled == Enabled::Enabled {
                    // `not-first-def-key`: the trailing space is suppressed unless
                    // the first key pressed is the chord's first definition key.
                    let order_suppresses = match state.cfg.suppress_space {
                        SuppressSpace::None => false,
                        SuppressSpace::NotFirstDefKey => {
                            let first_pressed =
                                KanataTransition::press_order(events).first().copied();
                            let first_def = state.first_def_key(target);
                            matches!((first_pressed, first_def), (Some(p), Some(d)) if p != d)
                        }
                    };
                    let (out, followups, is_followup) = state.resolve(target);
                    state.activate(&out, followups, is_followup, order_suppresses);
                    // Activation keeps zippy enabled.
                    state.enabled = Enabled::Enabled;
                } else {
                    // Disabled passthrough: the chord does NOT fire; the keys are
                    // typed literally in press order.
                    state.smart_space_sent = false;
                    for k in KanataTransition::press_order(events) {
                        state.visible.push(k);
                    }
                    state.prioritized = None;
                    state.followup_until_clear = None;
                    state.last_act_len = 0;
                    // Release resets the wait countdown.
                    state.enabled = Enabled::WaitEnable;
                    state.until_enabled = state.cfg.wait;
                }
            }
            KanataTransition::OrphanFreeRoll {
                followup,
                root,
                events,
            } => {
                if state.enabled == Enabled::Enabled {
                    let order = KanataTransition::press_order(events);
                    assert!(
                        state.rolled_parse_prefers_root(*followup, *root),
                        "a rolled succession is only generated where one parse is orphan-free"
                    );
                    // The orphan-free parse consumes every pressed key as the root
                    // chord, so the pending followup never fires and its word stays.
                    state.prioritized = None;
                    state.followup_until_clear = None;
                    let target = Target::Root(*root);
                    let order_suppresses = match state.cfg.suppress_space {
                        SuppressSpace::None => false,
                        SuppressSpace::NotFirstDefKey => {
                            let first_pressed = order.first().copied();
                            let first_def = state.first_def_key(&target);
                            matches!((first_pressed, first_def), (Some(p), Some(d)) if p != d)
                        }
                    };
                    let (out, followups, is_followup) = state.resolve(&target);
                    state.activate(&out, followups, is_followup, order_suppresses);
                    state.enabled = Enabled::Enabled;
                } else {
                    state.smart_space_sent = false;
                    for k in KanataTransition::press_order(events) {
                        state.visible.push(k);
                    }
                    state.prioritized = None;
                    state.followup_until_clear = None;
                    state.last_act_len = 0;
                    state.enabled = Enabled::WaitEnable;
                    state.until_enabled = state.cfg.wait;
                }
            }
            KanataTransition::FreeType { press, .. } => {
                // Naive oracle: predict ordinary literal typing. This is WRONG
                // whenever the typed keys form/complete a chord (the impl will
                // expand) — the PBT is meant to discover exactly that.
                state.smart_space_sent = false;
                for &k in press {
                    state.visible.push(k);
                }
                state.enabled = Enabled::WaitEnable;
                state.until_enabled = state.cfg.wait;
                state.prioritized = None;
                state.followup_until_clear = None;
                state.last_act_len = 0;
            }
        }
        state
    }

    fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
        // These guards keep SHRINKING inside valid space: proptest can shrink the
        // dictionary (in init_state) independently of a transition's stored keys,
        // which would otherwise produce inconsistent transitions (e.g. pressing
        // keys that no longer match the target chord, or free-typing keys that
        // became chord keys after the dict shrank) and spurious failures.
        match transition {
            KanataTransition::OrphanFreeRoll {
                followup,
                root,
                events,
            } => {
                // Shrinking the dictionary can invalidate the pair, so re-check it
                // rather than trusting what generation saw.
                if !state.roll_pair_is_unambiguous(*followup, *root) {
                    return false;
                }
                let (Some(f), Some(r)) =
                    (state.followup_key_set(*followup), state.root_key_set(*root))
                else {
                    return false;
                };
                let order = KanataTransition::press_order(events);
                // The followup's keys must land FIRST and still be held as the root's
                // remaining keys arrive — that ordering is what makes the gesture a roll
                // and both parses admissible. Shrinking the dictionary can leave a stored
                // event list whose order no longer satisfies it.
                let pressed: BTreeSet<char> = order.iter().copied().collect();
                let leading: BTreeSet<char> = order.iter().take(f.len()).copied().collect();
                pressed == r && leading == f
            }
            KanataTransition::ChordExpansion { target, events } => {
                let target_keys: Option<BTreeSet<char>> = match target {
                    // A fresh root while a followup is pending is deferred dimension 2;
                    // shrinking reaches it by dropping whatever cancelled the followup.
                    Target::Root(i) => state
                        .roots
                        .get(*i)
                        .filter(|_| state.prioritized.is_none())
                        .map(|r| {
                            let mut k = r.keys.clone();
                            if r.lead_space {
                                k.insert(' ');
                            }
                            k
                        }),
                    Target::Followup(i) => {
                        state.prioritized.as_ref().and_then(|c| c.get(*i)).map(|c| {
                            let mut k = c.keys.clone();
                            if c.lead_space {
                                k.insert(' ');
                            }
                            k
                        })
                    }
                };
                match target_keys {
                    Some(tk) => {
                        // Every target key is both pressed and released exactly
                        // once, with all presses preceding all releases so the full
                        // chord is held at the last press (guaranteed activation).
                        let pressed: Vec<char> = KanataTransition::press_order(events);
                        let released: Vec<char> = events
                            .iter()
                            .filter_map(|(_, a)| match a {
                                KeyAction::Release(c) => Some(*c),
                                KeyAction::Press(_) => None,
                            })
                            .collect();
                        let last_press = events
                            .iter()
                            .rposition(|(_, a)| matches!(a, KeyAction::Press(_)));
                        let first_release = events
                            .iter()
                            .position(|(_, a)| matches!(a, KeyAction::Release(_)));
                        let ordered = match (last_press, first_release) {
                            (Some(lp), Some(fr)) => lp < fr,
                            _ => true,
                        };
                        ordered
                            && pressed.iter().copied().collect::<BTreeSet<_>>() == tk
                            && released.iter().copied().collect::<BTreeSet<_>>() == tk
                    }
                    None => false,
                }
            }
            KanataTransition::FreeType { press, release } => {
                let chords = chord_keys(&state.roots);
                let th: BTreeSet<char> = state.taphold.iter().map(|k| k.input).collect();
                let ok = |k: &char| !chords.contains(k) && !th.contains(k);
                press.iter().all(ok) && release.iter().all(ok)
            }
            // Guard against the tap-hold list shrinking out from under a stored
            // index (init_state shrinks independently of transitions).
            KanataTransition::TapHoldTap(i) | KanataTransition::TapHoldHold(i) => {
                *i < state.taphold.len()
            }
            // A literal must stay a plain key; if the dict shrank a key into a
            // tap-hold input, drop it (tap-hold tap is covered by TapHoldTap).
            KanataTransition::Literal { key } => !state.taphold.iter().any(|k| k.input == *key),
            KanataTransition::Backspace => !state.visible.is_empty(),
            // Dimension 12: while a followup is pending the only idle the model
            // handles exactly is one that *crosses* the deadline (cancel → cleared-
            // but-enabled). A sub-deadline idle would leave the followup pending, and
            // a later root-target transition would then apply while pending — the
            // unmodeled "fresh root while a followup is pending" corner (dimension 2).
            // The generator only emits crossing idles here; this guard keeps that true
            // under shrinking. (`followup_until_clear == DEADLINE` whenever pending.)
            KanataTransition::Idle { ms } => match state.followup_until_clear {
                Some(budget) => *ms >= budget,
                None => true,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

fn arb_cfg() -> impl Strategy<Value = ModelCfg> {
    prop_oneof![
        Just(SmartSpace::None),
        Just(SmartSpace::AddOnly),
        Just(SmartSpace::Full),
    ]
    .prop_flat_map(|smart_space| {
        // suppress-space only has an effect with an active smart-space; pairing
        // it with `none` would just be inert (and warn at parse), so concentrate
        // coverage where the trailing space actually exists.
        let suppress: BoxedStrategy<SuppressSpace> = if smart_space == SmartSpace::None {
            Just(SuppressSpace::None).boxed()
        } else {
            prop_oneof![
                Just(SuppressSpace::None),
                Just(SuppressSpace::NotFirstDefKey)
            ]
            .boxed()
        };
        // Timers, generated independently within safe bounds:
        //  - chord_deadline ≥ 50: the proven floor for the ≤30-tick gesture span
        //    (PRESS_GAP_MAX was sized against 50), so every chord still forms.
        //  - followup_deadline generated *separately* (and allowed larger) so the
        //    followup-vs-initial divergence is exercised, not assumed equal.
        //  - wait > 250: above the tap-hold settle (TH_HOLD_TIMEOUT + 50), so a tap
        //    cannot re-enable zippy mid-gesture and desync the coarse oracle.
        let timers = (50u16..=100, 50u16..=150, 300u16..=600);
        // At 85 % the longest gesture (35 ticks) is held 199 ticks: below `wait`, so a
        // passthrough gesture cannot re-enable zippy before its release.
        let min_overlap = prop::option::of(1u8..=85);
        (suppress, timers, min_overlap).prop_map(
            move |(suppress_space, (chord_deadline, followup_deadline, wait), min_overlap)| {
                ModelCfg {
                    smart_space,
                    suppress_space,
                    chord_deadline,
                    followup_deadline,
                    wait,
                    min_overlap,
                }
            },
        )
    })
}

fn arb_out() -> impl Strategy<Value = Vec<OutItem>> {
    // Deferred dimension (ZIPPY_PBT_NOTES.md): `⌫` (backspace) in output — the
    // suffix-chord pattern — interacts with already-committed text and makes the
    // "tail length this activation owns" ambiguous; not modeled yet.
    let item = prop::sample::select(&['a', 'b', 'c', 'A', 'B', ' '][..]).prop_map(OutItem::Char);
    prop::collection::vec(item, 1..=4)
}

fn arb_child(depth: u32) -> BoxedStrategy<Child> {
    let followups = if depth == 0 {
        Just(Vec::new()).boxed()
    } else {
        prop::collection::vec(arb_child(depth - 1), 0..=1).boxed()
    };
    let keys =
        prop::collection::btree_set(prop::sample::select(INPUT_ALPHA), 1..=INPUT_ALPHA.len());
    (any::<bool>(), keys, arb_out(), followups)
        .prop_map(|(lead_space, keys, out, followups)| Child {
            lead_space,
            keys,
            out,
            // dedup sibling children by their full chord (lead space + key set)
            followups: dedup_children(followups),
        })
        .boxed()
}

fn dedup_children(children: Vec<Child>) -> Vec<Child> {
    let mut seen = BTreeSet::new();
    children
        .into_iter()
        .filter(|c| seen.insert((c.lead_space, c.keys.clone())))
        .collect()
}

/// 0..=2 tap-hold keys for the layout. Inputs are drawn from NONCHORD_ALPHA
/// (disjoint from chord keys), tap output = the key itself (an ordinary
/// keystroke), hold output = a distinct non-chord key. Empty is allowed (and is
/// the default for older seeds) — then the model reduces to the pure zippy SM.
fn arb_taphold() -> impl Strategy<Value = Vec<ThKey>> {
    // inputs/tap from the low half (u,v), hold from the high half (x,y) so a hold
    // output is never itself a tap-hold input.
    (0usize..=2).prop_map(|n| {
        (0..n)
            .map(|i| ThKey {
                input: NONCHORD_ALPHA[i],
                tap_out: NONCHORD_ALPHA[i],
                hold_out: NONCHORD_ALPHA[i + 3],
            })
            .collect()
    })
}

fn arb_root() -> impl Strategy<Value = Root> {
    (
        any::<bool>(),
        prop::collection::btree_set(prop::sample::select(INPUT_ALPHA), 1..=INPUT_ALPHA.len()),
        arb_out(),
        prop::collection::vec(arb_child(1), 0..=2),
    )
        .prop_map(|(lead_space, keys, out, followups)| Root {
            lead_space,
            keys,
            out,
            followups: dedup_children(followups),
        })
}

fn arb_roots() -> impl Strategy<Value = Vec<Root>> {
    prop::collection::vec(arb_root(), 1..=5).prop_map(|roots| {
        let mut seen = BTreeSet::new();
        let mut roots: Vec<Root> = roots
            .into_iter()
            .filter(|r| seen.insert(root_chord(r)))
            .collect();
        // Prune followups whose multi-key formation would eagerly activate a
        // sibling or root mid-press (unmodelable by the placement oracle). Needs
        // the full root key-set list, so it runs after roots are deduped.
        let root_chords: Vec<BTreeSet<char>> = roots.iter().map(root_chord).collect();
        for r in roots.iter_mut() {
            prune_unmodelable_followups(&mut r.followups, &root_chords);
        }
        roots
    })
}

// ---------------------------------------------------------------------------
// Physical gesture generators: typing vs chording, on absolute-ms timelines.
// The ranges are meant to be recalibrated from measured typing logs.
// ---------------------------------------------------------------------------

/// Press-to-press gap of a key that is released before the next press.
pub(super) const TYPING_GAP_MS: std::ops::RangeInclusive<u16> = 80..=250;
pub(super) const TYPING_HOLD_MS: std::ops::RangeInclusive<u16> = 50..=120;
/// How long before its release a rolled key's successor is pressed.
pub(super) const TYPING_ROLLOVER_OVERLAP_MS: std::ops::RangeInclusive<u16> = 0..=40;
pub(super) const TYPING_ROLLOVER_PROB: f64 = 0.3;
/// Max spread between the first and last press (and release) of one chord.
pub(super) const CHORD_SPREAD_MS: std::ops::RangeInclusive<u16> = 0..=30;
/// From the last chord press to the first chord release.
pub(super) const CHORD_HOLD_MS: std::ops::RangeInclusive<u16> = 50..=120;
pub(super) const CHORD_GAP_MS: std::ops::RangeInclusive<u16> = 400..=800;
/// From the last release of a chord to the first press of its followup.
pub(super) const FOLLOWUP_GAP_MS: std::ops::RangeInclusive<u16> = 0..=200;
pub(super) const GESTURE_IDLE_MS: u32 = 500;

#[derive(Clone, Debug)]
pub(super) struct KeyTiming {
    pub hold: u16,
    pub gap: u16,
    pub rollover: Option<u16>,
}

pub(super) fn arb_key_timing() -> impl Strategy<Value = KeyTiming> {
    (
        TYPING_HOLD_MS,
        TYPING_GAP_MS,
        prop::option::weighted(TYPING_ROLLOVER_PROB, TYPING_ROLLOVER_OVERLAP_MS),
    )
        .prop_map(|(hold, gap, rollover)| KeyTiming {
            hold,
            gap,
            rollover,
        })
}

/// Physical input events `(ms, is_press, sim key name)`.
pub(super) type Timeline = Vec<(u32, bool, String)>;

/// `(press, release)` ms of each key when `keys` are typed in order from `start`;
/// at most two keys are ever held at once.
pub(super) fn typing_times(keys: &[(String, KeyTiming)], start: u32) -> Vec<(u32, u32)> {
    let mut times = Vec::new();
    let mut press = start;
    let mut prev_release = start;
    for (i, (key, tm)) in keys.iter().enumerate() {
        let release = press + u32::from(tm.hold);
        times.push((press, release));
        let next_is_same = keys.get(i + 1).is_some_and(|(k, _)| k == key);
        let next = match tm.rollover {
            Some(overlap) if !next_is_same => release - u32::from(overlap),
            _ => press + u32::from(tm.gap.max(tm.hold + 1)),
        };
        assert!(next > press);
        press = next.max(prev_release + 1);
        prev_release = release;
    }
    times
}

pub(super) fn typing_timeline(keys: &[(String, KeyTiming)], times: &[(u32, u32)]) -> Timeline {
    keys.iter()
        .zip(times)
        .flat_map(|((key, _), &(press, release))| {
            [(press, true, key.clone()), (release, false, key.clone())]
        })
        .collect()
}

/// One chord gesture over `n` keys (indices): every key is pressed before any is released.
#[derive(Clone, Debug)]
pub(super) struct ChordGesture {
    pub press_order: Vec<usize>,
    pub press_offsets: Vec<u16>,
    pub release_order: Vec<usize>,
    pub release_offsets: Vec<u16>,
    pub hold: u16,
}

pub(super) fn arb_chord_gesture(n: usize) -> impl Strategy<Value = ChordGesture> {
    let idx: Vec<usize> = (0..n).collect();
    (
        Just(idx.clone()).prop_shuffle(),
        prop::collection::vec(CHORD_SPREAD_MS, n),
        Just(idx).prop_shuffle(),
        prop::collection::vec(CHORD_SPREAD_MS, n),
        CHORD_HOLD_MS,
    )
        .prop_map(
            |(press_order, press_offsets, release_order, release_offsets, hold)| ChordGesture {
                press_order,
                press_offsets,
                release_order,
                release_offsets,
                hold,
            },
        )
}

impl ChordGesture {
    /// The layout takes one event per tick, so same-ms events would blur a timing edge:
    /// presses get distinct times, and the first release comes exactly `hold` after them.
    pub(super) fn with_distinct_times(mut self) -> Self {
        for offsets in [&mut self.press_offsets, &mut self.release_offsets] {
            offsets.sort_unstable();
            let first = offsets[0];
            (0u16..).zip(offsets).for_each(|(i, o)| *o = *o - first + i);
        }
        self
    }
}

/// Returns the timeline and the time of the last release.
pub(super) fn chord_timeline(keys: &[String], g: &ChordGesture, start: u32) -> (Timeline, u32) {
    assert_eq!(keys.len(), g.press_order.len());
    let sorted = |v: &[u16]| {
        let mut v = v.to_vec();
        v.sort_unstable();
        v
    };
    let mut tl = Timeline::new();
    let press_at = sorted(&g.press_offsets);
    for (&k, &at) in g.press_order.iter().zip(&press_at) {
        tl.push((start + u32::from(at), true, keys[k].clone()));
    }
    let release_start = start + u32::from(*press_at.last().unwrap()) + u32::from(g.hold);
    let release_at = sorted(&g.release_offsets);
    for (&k, &at) in g.release_order.iter().zip(&release_at) {
        tl.push((release_start + u32::from(at), false, keys[k].clone()));
    }
    (tl, release_start + u32::from(*release_at.last().unwrap()))
}

/// Renders a timeline as a sim string (`d:k t:60 u:k ...`) followed by `tail_ms` idle.
/// Same-ms events keep their push order, except that releases go first.
pub(super) fn timeline_to_sim(mut tl: Timeline, tail_ms: u32) -> String {
    tl.sort_by_key(|&(at, is_press, _)| (at, is_press));
    let mut sim = Vec::new();
    let mut now = 0;
    for (at, is_press, key) in tl {
        if at > now {
            sim.push(format!("t:{}", at - now));
            now = at;
        }
        sim.push(format!("{}:{key}", if is_press { "d" } else { "u" }));
    }
    sim.push(format!("t:{tail_ms}"));
    sim.join(" ")
}

// ---------------------------------------------------------------------------
// SUT
// ---------------------------------------------------------------------------

pub struct Sut {
    kanata: Kanata,
    _guard: MutexGuard<'static, ()>,
}

impl Drop for Sut {
    fn drop(&mut self) {
        // Clear the global PRESSED_KEYS so a panic mid-scenario (the assertion
        // failure that drives shrinking) cannot leak held keys into later tests.
        crate::PRESSED_KEYS.lock().clear();
    }
}

fn osc_of(c: char) -> crate::OsCode {
    let tok = match c {
        ' ' => "spc".to_string(),
        '⌫' => "bspc".to_string(),
        c => c.to_string(),
    };
    str_to_oscode(&tok).expect("valid key")
}

fn pressed_insert(_osc: crate::OsCode) {
    #[cfg(not(all(target_os = "windows", not(feature = "interception_driver"))))]
    crate::PRESSED_KEYS.lock().insert(_osc);
    #[cfg(all(target_os = "windows", not(feature = "interception_driver")))]
    crate::PRESSED_KEYS
        .lock()
        .insert(_osc, web_time::Instant::now());
}

fn pressed_remove(osc: crate::OsCode) {
    crate::PRESSED_KEYS.lock().remove(&osc);
}

fn feed_press(k: &mut Kanata, c: char) {
    let o = osc_of(c);
    k.handle_input_event(&KeyEvent::new(o, KeyValue::Press))
        .unwrap();
    pressed_insert(o);
    k.tick_ms(1, &None).unwrap();
}

fn feed_release(k: &mut Kanata, c: char) {
    let o = osc_of(c);
    k.handle_input_event(&KeyEvent::new(o, KeyValue::Release))
        .unwrap();
    pressed_remove(o);
    k.tick_ms(1, &None).unwrap();
}

/// Output-stream key-state invariant: a key must never be pressed (`out:↓`)
/// twice without an intervening release (`out:↑`). A second down of an
/// already-held key relies on the OS coalescing the two into one held key, which
/// silently drops the second press's effect — this is exactly how a leading-space
/// chord activated space-first loses its smart-space trailing space (the eager
/// participating `Space` is never released before smart-space presses `Space`
/// again). Returns `Err` naming the offending key on the first violation.
///
/// Key *repeat* is a distinct event (not a second `Press`), so it is not a
/// counterexample; the PBT never generates repeats.
pub(super) fn check_no_double_press(events: &str) -> Result<(), String> {
    let mut down: BTreeSet<&str> = BTreeSet::new();
    for tok in events.split_whitespace() {
        if let Some(name) = tok.strip_prefix("out:↓") {
            if !down.insert(name) {
                return Err(format!("key {name} pressed twice without a release"));
            }
        } else if let Some(name) = tok.strip_prefix("out:↑") {
            down.remove(name);
        }
    }
    Ok(())
}

// ===========================================================================
// Capability-selected invariant catalog (shared spine)
// ===========================================================================
//
// Decomposition discipline (see ZIPPY_PBT_NOTES.md): kanata's features are
// modelled as the real runtime *components* (capabilities), NOT one cap per
// feature and never a cap named after a property. A test slice declares which
// capabilities its generated keymap exercises; the catalog runs exactly the
// invariants whose need-set is satisfied. `OutputKeyState` is universal, so the
// legality invariants run over every slice for free (coverage is multiplicative:
// a new invariant lights up every slice that has its caps).
//
// Selection rule: runs ⟺ needs_pos ⊆ present ∧ needs_neg ∩ present = ∅. The
// negative half is for degraded-mode twins (e.g. smart-space full vs none).

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Cap {
    /// The serialized output keystroke stream (which keys are down). Universal.
    OutputKeyState,
    /// The reconstructed visible-text buffer (zippychord + smart-space write it).
    VisibleText,
    /// Zippychord engine state (enabled/disabled, pending followups).
    ZippyState,
    /// Layout/layer resolution state (tap-hold, layers, oneshot, tap-dance, ...).
    LayoutState,
}

pub(super) type CapSet = BTreeSet<Cap>;

pub(super) fn capset(caps: &[Cap]) -> CapSet {
    caps.iter().copied().collect()
}

/// What an invariant sees after a transition: the raw cumulative output event
/// stream, plus whether the SUT is *quiescent* (all physical input keys released
/// and output flushed). Some invariants (e.g. clean-release) only hold at rest.
pub(super) struct InvCtx<'a> {
    pub events: &'a str,
    pub quiescent: bool,
    /// Just the output events emitted by the *current* transition (the cumulative
    /// `events` minus everything before this step). Event-stream invariants that
    /// reason about a single activation's keystrokes (e.g. eager-undo efficiency)
    /// use this; whole-stream legality invariants use `events`.
    pub step_events: &'a str,
    /// The reconstructed visible text *before* this transition — the buffer the
    /// `step_events` replay starts from.
    pub prev_text: &'a str,
    /// Whether this transition corrects an already-emitted parse, which re-types
    /// characters a provisional activation had erased.
    pub corrective: bool,
}

/// One catalog invariant, tagged with the component capabilities it requires
/// present (`needs_pos`) and absent (`needs_neg`). `id` is stable so
/// selection-parity checks can name it.
struct Invariant {
    id: &'static str,
    needs_pos: &'static [Cap],
    needs_neg: &'static [Cap],
    check: fn(&InvCtx) -> Result<(), String>,
}

impl Invariant {
    fn selected(&self, present: &CapSet) -> bool {
        self.needs_pos.iter().all(|c| present.contains(c))
            && self.needs_neg.iter().all(|c| !present.contains(c))
    }
}

fn inv_no_double_press(ctx: &InvCtx) -> Result<(), String> {
    check_no_double_press(ctx.events)
}

// NOTE: a tempting "no release without a matching press" invariant is NOT sound
// for kanata. Zippychord's capitalize idiom re-asserts a key as `↑X ↓X` while
// shift is held (see `sim_zippychord_capitalize`), and when the eager `↓X` was
// not emitted it issues a *phantom* `↑X` — harmless on a real OS (releasing an
// unheld key is a no-op). The catalog process discovered this by adding the
// invariant and watching it fail on intended behaviour; it was dropped rather
// than weakened to model the idiom. (Deferred: a refined version that tolerates
// the `↑X ↓X` re-assert could be added later.)

/// At rest (quiescent), no output key may remain held: every `out:↓` must have a
/// matching `out:↑`. Catches dangling held keys — e.g. the leading-space eager
/// `Space↓` that is never released. Subsumes modifier-balance at rest. Only runs
/// at quiescence (a key held mid-gesture is legitimate).
fn inv_clean_release(ctx: &InvCtx) -> Result<(), String> {
    if !ctx.quiescent {
        return Ok(());
    }
    let down = super::output_keys_down(ctx.events);
    if down.is_empty() {
        Ok(())
    } else {
        Err(format!("keys still held at rest: {}", down.join(", ")))
    }
}

/// Replay one transition's output events on the prior visible buffer, yielding the
/// ordered (insert char / delete) operations and the running buffer. Shared by the
/// text-efficiency/legality invariants. Modifiers set the shift state for casing;
/// non-printing keys are ignored. Returns the per-position "most recently deleted
/// value" trace alongside the final redundancy/void findings.
fn common_prefix_len(a: &[char], b: &[char]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// Replay one activation's output ops and measure two things:
/// - `redundant`: backspaces that deleted *below the common prefix* the impl could
///   have kept. A backspace-only replacement of old→new must delete down to
///   `common_prefix_len(old, new)` and no further; reaching a lower floor and
///   retyping those shared-prefix chars is pure waste. Crucially this is NOT "any
///   deleted char that reappears" — a char beyond the common prefix (e.g. a
///   coincidental match at the tail of a fully-different word) MUST be deleted to
///   reach the divergence, so retyping it is necessary, not redundant.
/// - `void_deletes`: backspaces on an empty buffer (deleting past the prompt).
///
/// "old" for an episode is the buffer at its peak (just before the burst's first
/// backspace); "new" is the text that episode *produced and that survived* — the
/// buffer just before the NEXT delete burst (the next episode's peak), or the final
/// buffer for the last episode. `floor` is the lowest length the burst reached.
/// Redundancy for the episode is `max(0, common_prefix(old,new) - floor)`.
///
/// Using the next episode's peak (not the global final buffer) is load-bearing once a
/// single step has more than one delete burst: an early episode that legitimately
/// rewrote a position (e.g. echoed lowercase `a` → uppercase `A` for `ab`->"A") must
/// not be blamed for a coincidental match against a final buffer that a *later*
/// episode produced by fully overwriting that position again. Each episode is judged
/// only against what it itself left on screen.
fn replay_step(prev_text: &str, step_events: &str) -> (usize, usize) {
    let mut buf: Vec<char> = prev_text.chars().collect();
    let mut shift = false;
    let mut void_deletes = 0usize;
    // Per delete-burst: (peak buffer before the burst, lowest length reached).
    let mut episodes: Vec<(Vec<char>, usize)> = Vec::new();
    let mut in_delete = false;
    let mut peak: Vec<char> = Vec::new();
    let mut floor = 0usize;
    for tok in step_events.split_whitespace() {
        let typed: Option<char> = if let Some(name) = tok.strip_prefix("out:↓") {
            match name {
                "LShift" | "RShift" => {
                    shift = true;
                    None
                }
                "BSpace" => {
                    if !in_delete {
                        in_delete = true;
                        peak = buf.clone();
                        floor = buf.len();
                    }
                    match buf.pop() {
                        Some(_) => floor = floor.min(buf.len()),
                        None => void_deletes += 1,
                    }
                    None
                }
                "Space" => Some(' '),
                n => key_to_char(n).map(|c| if shift { c.to_ascii_uppercase() } else { c }),
            }
        } else if let Some(name) = tok.strip_prefix("out:↑") {
            if matches!(name, "LShift" | "RShift") {
                shift = false;
            }
            None
        } else {
            None
        };
        if let Some(ch) = typed {
            if in_delete {
                episodes.push((std::mem::take(&mut peak), floor));
                in_delete = false;
            }
            buf.push(ch);
        }
    }
    if in_delete {
        episodes.push((peak, floor));
    }
    let redundant = episodes
        .iter()
        .enumerate()
        .map(|(i, (old, floor))| {
            // Judge each episode against the text it produced and that stood until
            // the next deletion (the next episode's peak), or the final buffer if it
            // is the last episode — never a later episode's overwrite of the same
            // position.
            let new = episodes
                .get(i + 1)
                .map(|(next_peak, _)| next_peak.as_slice())
                .unwrap_or(&buf);
            common_prefix_len(old, new).saturating_sub(*floor)
        })
        .sum();
    (redundant, void_deletes)
}

/// Number of backspaces that delete *below the common prefix* the impl could have
/// preserved across an eager/echo/followup replacement. >0 means wasted deletes
/// (correct net text, but fragile when deletes drop under load). Exposed for the
/// `sim_zippychord_redundant_echo_delete` repro and the detector unit tests.
pub(super) fn redundant_prefix_deletes(prev_text: &str, step_events: &str) -> usize {
    replay_step(prev_text, step_events).0
}

/// Efficiency: within a single activation, no backspace deletes below the common
/// prefix shared between the transiently-shown text (eager expansion or echoed input
/// keys) and the final text. Deleting a shared-prefix char and retyping it is pure
/// waste — and the source of corruption when those deletes drop under load / on a
/// laggy remote. The common-prefix optimization in `zippychord.rs` already preserves
/// prefixes *between expansions*; this is its teeth, and currently RED for the echoed-
/// input case (see `sim_zippychord_redundant_echo_delete`). It is a *live* catalog
/// invariant: to run the correctness-only suite green, disable it via
/// `KANATA_PBT_DISABLE_INVARIANTS=no_redundant_prefix_delete`. (Distinct from the
/// rejected `no_release_without_press`: the capitalize idiom re-asserts via `↑X ↓X`,
/// never via a backspace, so it is not flagged here.)
fn inv_no_redundant_prefix_delete(ctx: &InvCtx) -> Result<(), String> {
    // A corrective transition re-types what it must: the provisional followup fires and
    // erases part of the preceding word BEFORE the completing key arrives, so putting
    // that word back necessarily retypes those characters. Measured on `abc`->"B a" with
    // followup `abc d`->"B" and root `bd`: the followup deletes "a ", the correction
    // retypes "a " — and the restore already reuses the "B " it can. No accounting can
    // avoid it, because the delete happens before the correction is known to be needed.
    // Ordinary typing keeps the check, and is pinned byte-identically by
    // `sim_zippychord_ambiguous_followup_no_roll_stream_is_stable`.
    if ctx.corrective {
        return Ok(());
    }
    let redundant = redundant_prefix_deletes(ctx.prev_text, ctx.step_events);
    if redundant == 0 {
        Ok(())
    } else {
        Err(format!(
            "{redundant} char(s) backspaced then retyped identically (common prefix not \
             preserved across an eager/echo/followup replacement)"
        ))
    }
}

/// Legality: no backspace deletes past the start of the buffer (into the user's
/// pre-existing text / the prompt). Backspacing into earlier committed words is
/// legitimate (a followup replaces the prior word); deleting into the void is not.
fn inv_no_delete_into_void(ctx: &InvCtx) -> Result<(), String> {
    let (_, void_deletes) = replay_step(ctx.prev_text, ctx.step_events);
    if void_deletes == 0 {
        Ok(())
    } else {
        Err(format!(
            "{void_deletes} backspace(s) deleted past the start of the buffer"
        ))
    }
}

/// The single shared catalog. Authored once; every slice runs the selected
/// subset over the same tick. Add an entry here and it lights up every slice
/// that has its capabilities — no per-slice duplication.
static INVARIANTS: &[Invariant] = &[
    Invariant {
        id: "no_double_press",
        needs_pos: &[Cap::OutputKeyState],
        needs_neg: &[],
        check: inv_no_double_press,
    },
    Invariant {
        id: "clean_release",
        needs_pos: &[Cap::OutputKeyState],
        needs_neg: &[],
        check: inv_clean_release,
    },
    // OPEN finding: fires on a large fraction of chords (any whose output extends its
    // echoed input keys). Live so the PBT surfaces *every* instance; disable with
    // `KANATA_PBT_DISABLE_INVARIANTS=no_redundant_prefix_delete` to run the
    // correctness-only suite green. See ZIPPY_PBT_NOTES.md.
    Invariant {
        id: "no_redundant_prefix_delete",
        needs_pos: &[Cap::OutputKeyState, Cap::VisibleText],
        needs_neg: &[],
        check: inv_no_redundant_prefix_delete,
    },
    Invariant {
        id: "no_delete_into_void",
        needs_pos: &[Cap::OutputKeyState, Cap::VisibleText],
        needs_neg: &[],
        check: inv_no_delete_into_void,
    },
];

/// Invariant ids switched off via `KANATA_PBT_DISABLE_INVARIANTS` (comma-separated).
/// Lets a run opt out of an invariant without editing the catalog — e.g. disable the
/// OPEN `no_redundant_prefix_delete` efficiency check to run the correctness-only
/// suite green: `KANATA_PBT_DISABLE_INVARIANTS=no_redundant_prefix_delete cargo test`.
fn parse_disabled_list(s: &str) -> BTreeSet<String> {
    s.split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
        .collect()
}

fn disabled_invariant_ids() -> BTreeSet<String> {
    std::env::var("KANATA_PBT_DISABLE_INVARIANTS")
        .ok()
        .map(|s| parse_disabled_list(&s))
        .unwrap_or_default()
}

/// Run every selected, non-disabled invariant over one transition's outcome; returns
/// the offending invariant id + message on the first violation.
pub(super) fn run_invariants(present: &CapSet, ctx: &InvCtx) -> Result<(), (&'static str, String)> {
    run_invariants_filtered(present, ctx, &disabled_invariant_ids())
}

fn run_invariants_filtered(
    present: &CapSet,
    ctx: &InvCtx,
    disabled: &BTreeSet<String>,
) -> Result<(), (&'static str, String)> {
    for inv in INVARIANTS {
        if inv.selected(present) && !disabled.contains(inv.id) {
            (inv.check)(ctx).map_err(|e| (inv.id, e))?;
        }
    }
    Ok(())
}

/// Ids of the invariants selected for a slice. Used by the selection self-tests
/// to assert a non-empty, expected footprint — a slice can otherwise be green
/// purely because every property touching its weak spot was deselected.
pub(super) fn selected_ids(present: &CapSet) -> Vec<&'static str> {
    INVARIANTS
        .iter()
        .filter(|i| i.selected(present))
        .map(|i| i.id)
        .collect()
}

/// Reconstruct net visible text from raw `out:↓X`/`out:↑X` events.
pub(super) fn net_text(events: &str) -> String {
    let mut out: Vec<char> = Vec::new();
    let mut shift = false;
    for tok in events.split_whitespace() {
        if let Some(name) = tok.strip_prefix("out:↓") {
            match name {
                "LShift" | "RShift" => shift = true,
                "BSpace" => {
                    out.pop();
                }
                "Space" => out.push(' '),
                n => {
                    if let Some(c) = key_to_char(n) {
                        out.push(if shift { c.to_ascii_uppercase() } else { c });
                    }
                }
            }
        } else if let Some(name) = tok.strip_prefix("out:↑") {
            if matches!(name, "LShift" | "RShift") {
                shift = false;
            }
        }
    }
    out.into_iter().collect()
}

/// Net output keys from raw `out:↓X`/`out:↑X` events: each key name (prefixed `S-`
/// while a shift is held), with `BSpace` removing the last one. Unlike `net_text` it
/// keeps every key name, so it needs no char decoding of layout-specific keycodes.
pub(super) fn net_keys(events: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut shift = false;
    for tok in events.split_whitespace() {
        if let Some(name) = tok.strip_prefix("out:↓") {
            match name {
                "LShift" | "RShift" => shift = true,
                "BSpace" => {
                    out.pop();
                }
                n if shift => out.push(format!("S-{n}")),
                n => out.push(n.to_string()),
            }
        } else if let Some(name) = tok.strip_prefix("out:↑") {
            if matches!(name, "LShift" | "RShift") {
                shift = false;
            }
        }
    }
    out
}

fn key_to_char(name: &str) -> Option<char> {
    // Generated smart-space punctuation (default set is `.`/`,`/`;`; only `.` is
    // generated, the only one whose output key-name we pin here).
    if name == "Dot" {
        return Some('.');
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => Some(c.to_ascii_lowercase()),
        _ => None,
    }
}

pub(super) fn sut_net_text(k: &Kanata) -> String {
    let events = k.kbd_out.outputs.events.join(" ");
    net_text(&events)
}

/// The visible text a chord's output renders to (apply each `OutItem` to a buffer).
/// Distinct from `out_to_tsv`, which renders a backspace as the literal `⌫` glyph.
fn out_display_string(out: &[OutItem]) -> String {
    let mut buf: Vec<char> = Vec::new();
    for item in out {
        match item {
            OutItem::Char(c) => buf.push(*c),
            OutItem::Backspace => {
                buf.pop();
            }
        }
    }
    buf.into_iter().collect()
}

/// The sequence of *owned* visible-text states (the text past `prev_text`) the SUT
/// passes through while replaying one transition's output events — i.e. the buffer
/// after every output token. Used to see which intermediate expansions were
/// transiently displayed within a single gesture.
fn owned_text_trajectory(prev_text: &str, step_events: &str) -> Vec<String> {
    let base = prev_text.chars().count();
    let mut buf: Vec<char> = prev_text.chars().collect();
    let mut shift = false;
    let mut states = Vec::new();
    for tok in step_events.split_whitespace() {
        if let Some(name) = tok.strip_prefix("out:↓") {
            match name {
                "LShift" | "RShift" => shift = true,
                "BSpace" => {
                    buf.pop();
                }
                "Space" => buf.push(' '),
                n => {
                    if let Some(c) = key_to_char(n) {
                        buf.push(if shift { c.to_ascii_uppercase() } else { c });
                    }
                }
            }
        } else if let Some(name) = tok.strip_prefix("out:↑") {
            if matches!(name, "LShift" | "RShift") {
                shift = false;
            }
        }
        states.push(buf.iter().skip(base).collect());
    }
    states
}

/// Over-eager chord expansion: while the user is pressing the keys of one chord, an
/// *independent* chord whose key-set is a proper subset of those keys fires eagerly
/// and shows its own expansion, which is then thrown away as the larger chord
/// completes (e.g. pressing the keys of `sure` flashes `er`->"error" then
/// `res`->"response" before settling on "sure"). The net text is correct, so the
/// net-text oracle is blind; this catches the visible churn.
///
/// Returns a description when over-eager churn is detected. Only independent *root*
/// chords count: a followup is a deliberate multi-step refinement (`dy`->"day" then
/// `dy 1`->"Monday") generated as a *separate* gesture, so it never appears inside a
/// single root gesture and cannot false-positive here. A sub-chord whose expansion is
/// a *prefix* the final output extends (`ab`->"XY" inside `abc`->"XYZ") is the
/// legitimate overlap optimization, not churn, so it is excluded.
fn detect_overeager_expansion(
    ref_state: &KanataModel,
    transition: &KanataTransition,
    prev_text: &str,
    step_events: &str,
) -> Option<String> {
    let (target, events) = match transition {
        KanataTransition::ChordExpansion { target, events } => (target, events),
        _ => return None,
    };
    let target_root = match target {
        Target::Root(i) => Some(*i),
        Target::Followup(_) => return None,
    };
    let press_order = KanataTransition::press_order(events);
    let gesture_keys: BTreeSet<char> = press_order.iter().copied().collect();
    // While a chord is forming the input keys are echoed through verbatim, so the
    // owned text passes through every prefix of the pressed-key string. A trajectory
    // state that is merely such an echo prefix is NOT a sub-chord expansion — even if
    // its characters happen to equal a sub-chord's output (e.g. `a`->"c" vs the echoed
    // key `c`). Lower-cased so it ignores the shift state the echo may carry.
    let echo: String = press_order.iter().flat_map(|c| c.to_lowercase()).collect();
    let is_echo_prefix = |o: &str| echo.starts_with(&o.to_lowercase());
    let trajectory = owned_text_trajectory(prev_text, step_events);
    let final_owned = trajectory.last().cloned().unwrap_or_default();
    for (i, sub) in ref_state.roots.iter().enumerate() {
        if Some(i) == target_root {
            continue;
        }
        let sub_keys = root_chord(sub);
        // Proper subset of the keys held in this gesture.
        if sub_keys.len() >= gesture_keys.len() || !sub_keys.is_subset(&gesture_keys) {
            continue;
        }
        let disp = out_display_string(&sub.out);
        if disp.is_empty() {
            continue;
        }
        // The final output extends this expansion (a kept prefix) => legitimate
        // overlap, not churn.
        if final_owned.starts_with(&disp) {
            continue;
        }
        // The sub-chord's expansion was shown on screen (optionally with its trailing
        // smart space) then discarded — and as a genuine *expansion*, not just the
        // echo of the input keys that coincidentally spells the same thing.
        let with_space = format!("{disp} ");
        if trajectory
            .iter()
            .any(|o| (o == &disp || o == &with_space) && !is_echo_prefix(o))
        {
            return Some(format!(
                "sub-chord {{{}}}->\"{disp}\" (keys ⊊ gesture {{{}}}) was displayed then \
                 discarded while forming the larger chord (final owned text \"{final_owned}\")",
                sub_keys.iter().collect::<String>(),
                gesture_keys.iter().collect::<String>(),
            ));
        }
    }
    None
}

impl StateMachineTest for Sut {
    type SystemUnderTest = Sut;
    type Reference = KanataRef;

    fn init_test(ref_state: &KanataModel) -> Self::SystemUnderTest {
        let guard = cfg_parse_guard();
        crate::PRESSED_KEYS.lock().clear();
        let mut fc = FxHashMap::default();
        fc.insert("file".to_string(), ref_state.tsv());
        let kanata =
            Kanata::new_from_str(&ref_state.cfg_string(), fc).expect("generated cfg must parse");
        Sut {
            kanata,
            _guard: guard,
        }
    }

    fn apply(
        mut state: Self::SystemUnderTest,
        ref_state: &KanataModel,
        transition: KanataTransition,
    ) -> Self::SystemUnderTest {
        let k = &mut state.kanata;
        // Output events emitted before this transition — used to slice out just
        // this step's keystrokes (the per-activation efficiency invariants need the
        // single-activation delta, not the cumulative stream).
        let before_len = k.kbd_out.outputs.events.len();
        match &transition {
            KanataTransition::Idle { ms } => {
                k.tick_ms(*ms as u128, &None).unwrap();
            }
            KanataTransition::Literal { key } => {
                feed_press(k, *key);
                feed_release(k, *key);
            }
            KanataTransition::Backspace => {
                feed_press(k, '⌫');
                feed_release(k, '⌫');
            }
            KanataTransition::TapHoldTap(i) => {
                // Press + release before the hold timeout => tap output. The
                // settle tick stays below WAIT so it can't re-enable mid-transition
                // (the reference doesn't decrement until_enabled here); the bimodal
                // idle generator guarantees no idle lands in the ambiguous middle.
                let c = ref_state.taphold[*i].input;
                feed_press(k, c);
                k.tick_ms(4, &None).unwrap();
                feed_release(k, c);
                k.tick_ms((TH_HOLD_TIMEOUT + 50) as u128, &None).unwrap();
            }
            KanataTransition::TapHoldHold(i) => {
                // Hold past the hold timeout => hold output, then release.
                let c = ref_state.taphold[*i].input;
                feed_press(k, c);
                k.tick_ms((TH_HOLD_TIMEOUT + 5) as u128, &None).unwrap();
                feed_release(k, c);
                k.tick_ms(50, &None).unwrap();
            }
            KanataTransition::OrphanFreeRoll { events, .. }
            | KanataTransition::ChordExpansion { events, .. } => {
                let presses = KanataTransition::press_order(events).len();
                let spread: u32 = events[1..presses]
                    .iter()
                    .map(|(delay, _)| u32::from(*delay) + 1)
                    .sum();
                for (i, (delay, action)) in events.iter().enumerate() {
                    if let (true, Some(p)) = (i == presses, ref_state.cfg.min_overlap) {
                        let p = u32::from(p);
                        k.tick_ms((spread * p).div_ceil(100 - p).into(), &None)
                            .unwrap();
                    }
                    if *delay > 0 {
                        k.tick_ms(*delay as u128, &None).unwrap();
                    }
                    match action {
                        KeyAction::Press(c) => feed_press(k, *c),
                        KeyAction::Release(c) => feed_release(k, *c),
                    }
                }
            }
            KanataTransition::FreeType { press, release } => {
                for &c in press {
                    feed_press(k, c);
                }
                k.tick_ms(1, &None).unwrap();
                for &c in release {
                    feed_release(k, c);
                }
            }
        }
        let all = &k.kbd_out.outputs.events;
        let raw = all.join(" ");
        // This transition's own output delta, and the visible text just before it —
        // the starting buffer for the per-activation efficiency/legality replay.
        let step_events = all[before_len..].join(" ");
        let prev_text = net_text(&all[..before_len].join(" "));
        // Capability-selected catalog invariants (independent of the net-text
        // oracle, which is blind to OS key coalescing). This slice's components:
        // the output stream, the visible-text buffer, the zippy engine, and the
        // layout/layer resolution (tap-hold keys).
        let present = capset(&[
            Cap::OutputKeyState,
            Cap::VisibleText,
            Cap::ZippyState,
            Cap::LayoutState,
        ]);
        // Every generated transition presses then releases all its keys, so the
        // SUT is quiescent afterwards (no physical key held) — clean-release then
        // requires the output stream to be balanced too.
        let quiescent = crate::PRESSED_KEYS.lock().is_empty();
        let ctx = InvCtx {
            events: &raw,
            quiescent,
            step_events: &step_events,
            prev_text: &prev_text,
            corrective: matches!(transition, KanataTransition::OrphanFreeRoll { .. }),
        };
        if let Err((id, e)) = run_invariants(&present, &ctx) {
            panic!(
                "invariant `{id}` violated: {e}\n  transition: {transition:?}\n  cfg: {}\n  dict: {}\n  raw: {raw}",
                ref_state.cfg_string(),
                ref_state.tsv().replace('\n', " | "),
            );
        }
        // Model-aware invariant (needs the dictionary, so it lives here rather than in
        // the event-stream-only catalog): no over-eager expansion of an independent
        // sub-chord while forming a larger chord. Honors the same disable env var.
        if !disabled_invariant_ids().contains("no_overeager_expansion")
            && let Some(msg) =
                detect_overeager_expansion(ref_state, &transition, &prev_text, &step_events)
        {
            panic!(
                "invariant `no_overeager_expansion` violated: {msg}\n  transition: {transition:?}\n  cfg: {}\n  dict: {}\n  raw: {raw}",
                ref_state.cfg_string(),
                ref_state.tsv().replace('\n', " | "),
            );
        }
        let got = sut_net_text(k);
        let expected: String = ref_state.visible.iter().collect();
        assert_eq!(
            expected,
            got,
            "\n  transition: {:?}\n  cfg: {}\n  dict: {}\n  raw: {}",
            transition,
            ref_state.cfg_string(),
            ref_state.tsv().replace('\n', " | "),
            raw
        );
        state
    }
}

/// Generator reach for the orphan-preference region: a dictionary is only useful
/// here if some followup's keys are a strict subset of some root's, and the rolled
/// transition is only offered when that pair exists. Both rates are measured rather
/// than assumed — a rate of zero would make the invariant below vacuous.
#[test]
fn orphan_free_roll_region_is_reachable() {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let strategy = <KanataRef as ReferenceStateMachine>::init_state();
    // Sized so the sampled-roll count is not a handful: the guards that keep the rule
    // unambiguous make eligible pairs a minority of an already-filtered population, and
    // a single-digit count would turn any generator retune into a spurious failure.
    let (mut dicts_with_pair, mut rolls, samples) = (0usize, 0usize, 2000usize);
    for _ in 0..samples {
        let mut m = strategy
            .new_tree(&mut runner)
            .expect("dict generates")
            .current();
        let pair = m.roots.iter().enumerate().find_map(|(ri, r)| {
            let mut rk = r.keys.clone();
            if r.lead_space {
                rk.insert(' ');
            }
            r.followups.iter().position(|c| {
                let mut fk = c.keys.clone();
                if c.lead_space {
                    fk.insert(' ');
                }
                fk.is_subset(&rk) && fk.len() < rk.len()
            })?;
            Some(ri)
        });
        if pair.is_none() {
            continue;
        }
        dicts_with_pair += 1;
        // Put the model in the state the rolled transition needs: a pending followup.
        let root = m.roots[pair.unwrap()].clone();
        m.prioritized = Some(root.followups.clone());
        m.followup_until_clear = Some(m.cfg.followup_deadline);
        let tr = <KanataRef as ReferenceStateMachine>::transitions(&m)
            .new_tree(&mut runner)
            .expect("transition generates")
            .current();
        if matches!(tr, KanataTransition::OrphanFreeRoll { .. }) {
            rolls += 1;
        }
    }
    println!(
        "orphan-roll reach: {dicts_with_pair}/{samples} dictionaries carry an ambiguous \
         followup; {rolls} of those sampled a rolled transition \
         (enforced={ZIP4_ORPHAN_PREFERENCE_ENFORCED})"
    );
    assert!(
        dicts_with_pair > 0,
        "no generated dictionary had a followup whose keys are a strict subset of a root's, \
         so the orphan-preference invariant would have nothing to bite on"
    );
    assert_eq!(
        ZIP4_ORPHAN_PREFERENCE_ENFORCED,
        rolls > 0,
        "rolled transitions must be generated exactly when the rule is enforced; \
         {rolls} were sampled from {dicts_with_pair} eligible dictionaries"
    );
}

prop_state_machine_persisted! {
    #![proptest_config(Config { cases: 3000, .. Config::default() })]
    #[test]
    fn zippychord_state_machine(sequential 1..32 => Sut);
}

// ---------------------------------------------------------------------------
// Reference self-consistency tests: drive KanataRef::apply directly and check the
// predicted `visible` against hand-computed expectations. These validate that
// the oracle is trustworthy (so a state-machine failure means a real impl bug,
// not a reference bug).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod reference_tests {
    use super::*;

    fn out(s: &str) -> Vec<OutItem> {
        s.chars().map(OutItem::Char).collect()
    }
    fn root(lead_space: bool, keys: &str, o: &str, followups: Vec<Child>) -> Root {
        Root {
            lead_space,
            keys: keys.chars().collect(),
            out: out(o),
            followups,
        }
    }
    fn child(lead_space: bool, keys: &str, o: &str, followups: Vec<Child>) -> Child {
        Child {
            lead_space,
            keys: keys.chars().collect(),
            out: out(o),
            followups,
        }
    }
    fn model(smart_space: SmartSpace, roots: Vec<Root>) -> KanataModel {
        model_suppress(smart_space, SuppressSpace::None, roots)
    }
    fn model_suppress(
        smart_space: SmartSpace,
        suppress_space: SuppressSpace,
        roots: Vec<Root>,
    ) -> KanataModel {
        KanataModel {
            cfg: ModelCfg {
                smart_space,
                suppress_space,
                chord_deadline: DEADLINE,
                followup_deadline: DEADLINE,
                wait: WAIT,
                min_overlap: None,
            },
            roots,
            taphold: vec![],
            enabled: Enabled::Enabled,
            until_enabled: 0,
            visible: vec![],
            prioritized: None,
            last_act_len: 0,
            smart_space_sent: false,
            followup_until_clear: None,
        }
    }
    fn chord(target: Target, keys: &str) -> KanataTransition {
        // All presses (delay 0) then all releases — the smart generator's
        // invariant — so the reference's disabled-passthrough press order is well
        // defined. The enabled path ignores the events entirely.
        let mut events: Vec<(u16, KeyAction)> =
            keys.chars().map(|c| (0u16, KeyAction::Press(c))).collect();
        events.extend(keys.chars().map(|c| (0u16, KeyAction::Release(c))));
        KanataTransition::ChordExpansion { target, events }
    }
    fn apply(m: KanataModel, tr: &KanataTransition) -> KanataModel {
        <KanataRef as ReferenceStateMachine>::apply(m, tr)
    }
    fn vis(m: &KanataModel) -> String {
        m.visible.iter().collect()
    }

    #[test]
    fn ref_single_fresh() {
        let m = model(SmartSpace::None, vec![root(false, "ab", "xy", vec![])]);
        let m = apply(m, &chord(Target::Root(0), "ab"));
        assert_eq!("xy", vis(&m));
    }

    #[test]
    fn ref_two_words_append() {
        let m = model(
            SmartSpace::None,
            vec![root(false, "a", "P", vec![]), root(false, "b", "Q", vec![])],
        );
        let m = apply(m, &chord(Target::Root(0), "a"));
        let m = apply(m, &chord(Target::Root(1), "b"));
        assert_eq!("PQ", vis(&m));
    }

    #[test]
    fn ref_target_is_final_chord_output() {
        // Pressing the larger chord's keys yields its output regardless of any
        // smaller subset chord (the reference places the target output).
        let m = model(
            SmartSpace::None,
            vec![
                root(false, "a", "P", vec![]),
                root(false, "ab", "QQ", vec![]),
            ],
        );
        let m = apply(m, &chord(Target::Root(1), "ab"));
        assert_eq!("QQ", vis(&m));
    }

    #[test]
    fn ref_leading_space_swallowed() {
        // " a" -> "a": the participating space is not part of the output.
        let m = model(SmartSpace::None, vec![root(true, "a", "a", vec![])]);
        let m = apply(m, &chord(Target::Root(0), "a "));
        assert_eq!("a", vis(&m));
    }

    #[test]
    fn ref_followup_replaces_prior() {
        let m = model(
            SmartSpace::None,
            vec![root(false, "a", "X", vec![child(false, "b", "Y", vec![])])],
        );
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("X", vis(&m));
        let m = apply(m, &chord(Target::Followup(0), "b"));
        assert_eq!("Y", vis(&m));
    }

    #[test]
    fn ref_followup_deadline_expiry_clears_but_stays_enabled() {
        // Dimension 12: a root with a pending followup, then an idle that crosses the
        // followup deadline. The model cancels the followup, keeps the committed text,
        // and stays Enabled — so a subsequent *fresh* root APPENDS (does not replace).
        let m = model(
            SmartSpace::None,
            vec![
                root(false, "a", "X", vec![child(false, "b", "Y", vec![])]),
                root(false, "c", "Z", vec![]),
            ],
        );
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("X", vis(&m));
        assert!(m.prioritized.is_some());
        assert_eq!(Some(DEADLINE), m.followup_until_clear);

        // Idle past the deadline: followup cancelled, zippy still Enabled.
        let m = apply(m, &KanataTransition::Idle { ms: DEADLINE + 10 });
        assert_eq!("X", vis(&m), "committed text is untouched by expiry");
        assert!(m.prioritized.is_none(), "followup cancelled");
        assert_eq!(None, m.followup_until_clear);
        assert_eq!(Enabled::Enabled, m.enabled, "stays enabled, not disabled");

        // A fresh root now appends rather than replacing the prior word.
        let m = apply(m, &chord(Target::Root(1), "c"));
        assert_eq!("XZ", vis(&m));
    }

    #[test]
    fn ref_followup_still_fires_when_no_idle_intervenes() {
        // Control for the test above: with no crossing idle, the followup replaces.
        let m = model(
            SmartSpace::None,
            vec![root(false, "a", "X", vec![child(false, "b", "Y", vec![])])],
        );
        let m = apply(m, &chord(Target::Root(0), "a"));
        let m = apply(m, &chord(Target::Followup(0), "b"));
        assert_eq!("Y", vis(&m));
    }

    #[test]
    fn ref_smart_space_full_punct_erases_trailing_space() {
        // smart-space full: expansion "X" -> "X " (trailing space, Sent). A following
        // punctuation literal '.' erases the space -> "X.". A non-punct literal does
        // not (control).
        let m = model(SmartSpace::Full, vec![root(false, "a", "X", vec![])]);
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("X ", vis(&m));
        assert!(m.smart_space_sent);
        let m = apply(m, &KanataTransition::Literal { key: '.' });
        assert_eq!("X.", vis(&m), "punctuation must erase the auto-added space");

        // Control: a non-punct literal keeps the space.
        let m2 = model(SmartSpace::Full, vec![root(false, "a", "X", vec![])]);
        let m2 = apply(m2, &chord(Target::Root(0), "a"));
        let m2 = apply(m2, &KanataTransition::Literal { key: 'u' });
        assert_eq!("X u", vis(&m2), "a non-punct literal must keep the space");
    }

    #[test]
    fn ref_backspace_ends_smart_space() {
        // "X " minus its space by Backspace; the '.' must not erase the 'X'.
        let m = model(SmartSpace::Full, vec![root(false, "a", "X", vec![])]);
        let m = apply(m, &chord(Target::Root(0), "a"));
        let m = apply(m, &KanataTransition::Backspace);
        let m = apply(m, &KanataTransition::Literal { key: '.' });
        assert_eq!("X.", vis(&m));
    }

    #[test]
    fn ref_smart_space_add_only_appends_space() {
        let m = model(SmartSpace::AddOnly, vec![root(false, "a", "X", vec![])]);
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("X ", vis(&m));
    }

    #[test]
    fn ref_smart_space_followup_replaces_with_trailing_space() {
        let m = model(
            SmartSpace::AddOnly,
            vec![root(
                false,
                "a",
                "day",
                vec![child(false, "b", "Monday", vec![])],
            )],
        );
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("day ", vis(&m));
        let m = apply(m, &chord(Target::Followup(0), "b"));
        assert_eq!("Monday ", vis(&m));
    }

    #[test]
    fn ref_suppress_not_first_def_key() {
        // Chord {a,b}; first def key is the min, 'a'.
        // Press 'a' first (== first def) -> keep the trailing space.
        let m = model_suppress(
            SmartSpace::AddOnly,
            SuppressSpace::NotFirstDefKey,
            vec![root(false, "ab", "X", vec![])],
        );
        let kept = apply(m, &chord(Target::Root(0), "ab"));
        assert_eq!("X ", vis(&kept));

        // Press 'b' first (!= first def) -> suppress the trailing space.
        let m = model_suppress(
            SmartSpace::AddOnly,
            SuppressSpace::NotFirstDefKey,
            vec![root(false, "ab", "X", vec![])],
        );
        let suppressed = apply(m, &chord(Target::Root(0), "ba"));
        assert_eq!("X", vis(&suppressed));
    }

    #[test]
    fn ref_suppress_not_first_def_key_leading_space() {
        // Leading-space chord " a" -> "a"; first def key is SPACE.
        // SPACE first (== first def) -> keep trailing space -> "a ".
        let m = model_suppress(
            SmartSpace::Full,
            SuppressSpace::NotFirstDefKey,
            vec![root(true, "a", "a", vec![])],
        );
        let kept = apply(m, &chord(Target::Root(0), " a"));
        assert_eq!("a ", vis(&kept));

        // 'a' first (!= first def SPACE) -> suppress -> "a".
        let m = model_suppress(
            SmartSpace::Full,
            SuppressSpace::NotFirstDefKey,
            vec![root(true, "a", "a", vec![])],
        );
        let suppressed = apply(m, &chord(Target::Root(0), "a "));
        assert_eq!("a", vis(&suppressed));
    }

    #[test]
    fn ref_suppress_followup_single_key_never_suppressed() {
        // A single-key followup has only one possible first pressed key, which is
        // therefore always its first def key -> it keeps its trailing space.
        let m = model_suppress(
            SmartSpace::AddOnly,
            SuppressSpace::NotFirstDefKey,
            vec![root(
                false,
                "ab",
                "day",
                vec![child(false, "c", "Monday", vec![])],
            )],
        );
        // Root pressed 'a' first (== def) -> "day ".
        let m = apply(m, &chord(Target::Root(0), "ab"));
        assert_eq!("day ", vis(&m));
        let m = apply(m, &chord(Target::Followup(0), "c"));
        assert_eq!("Monday ", vis(&m));
    }

    #[test]
    fn ref_multi_key_followup_replaces_and_smart_spaces() {
        // `vb` -> `vibe`, `vb cd` -> `vibing`: a multi-key followup replaces the
        // root's output (and its trailing smart space) with its own.
        let m = model(
            SmartSpace::Full,
            vec![root(
                false,
                "bv",
                "vibe",
                vec![child(false, "cd", "vibing", vec![])],
            )],
        );
        let m = apply(m, &chord(Target::Root(0), "bv"));
        assert_eq!("vibe ", vis(&m));
        // Followup pressed with both keys -> prior word + space erased, replaced.
        let m = apply(m, &chord(Target::Followup(0), "cd"));
        assert_eq!("vibing ", vis(&m));
    }

    #[test]
    fn ref_suppress_multi_key_followup_order_dependent() {
        // With >1 key a followup CAN be press-order-suppressed: its first def key
        // is the minimum char ('c'). Pressing 'd' first (!= def) suppresses the
        // trailing space; pressing 'c' first keeps it.
        let mk = || {
            model_suppress(
                SmartSpace::AddOnly,
                SuppressSpace::NotFirstDefKey,
                vec![root(
                    false,
                    "ab",
                    "day",
                    vec![child(false, "cd", "Monday", vec![])],
                )],
            )
        };
        let m = apply(mk(), &chord(Target::Root(0), "ab"));
        // Followup pressed 'd' first (!= def 'c') -> space suppressed.
        let suppressed = apply(m.clone(), &chord(Target::Followup(0), "dc"));
        assert_eq!("Monday", vis(&suppressed));
        // Followup pressed 'c' first (== def) -> space kept.
        let kept = apply(m, &chord(Target::Followup(0), "cd"));
        assert_eq!("Monday ", vis(&kept));
    }

    #[test]
    fn ref_leading_space_followup_first_def_key_is_space() {
        // ` w  a` Washington case: a leading-space followup's first def key is the
        // space. Pressing space first keeps the trailing space; a letter first
        // suppresses it.
        let mk = || {
            model_suppress(
                SmartSpace::AddOnly,
                SuppressSpace::NotFirstDefKey,
                vec![root(
                    true,
                    "b",
                    "wash",
                    vec![child(true, "a", "Washington", vec![])],
                )],
            )
        };
        let m = apply(mk(), &chord(Target::Root(0), "b "));
        // Followup keys are {a, space}; press 'a' first (!= def space) -> suppress.
        let suppressed = apply(m.clone(), &chord(Target::Followup(0), "a "));
        assert_eq!("Washington", vis(&suppressed));
        // Press space first (== def) -> trailing space kept.
        let kept = apply(m, &chord(Target::Followup(0), " a"));
        assert_eq!("Washington ", vis(&kept));
    }

    #[test]
    fn ref_literal_disables_then_idle_reenables() {
        let m = model(SmartSpace::None, vec![root(false, "a", "X", vec![])]);
        // Type a non-chord literal: appended, zippy goes to WaitEnable.
        let m = apply(m, &KanataTransition::Literal { key: 'z' });
        assert_eq!("z", vis(&m));
        assert_eq!(Enabled::WaitEnable, m.enabled);
        // A chord while WaitEnable does not fire: passthrough of its keys.
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("za", vis(&m));
        // A full idle re-enables; now the chord fires.
        let m = apply(m, &KanataTransition::Idle { ms: WAIT + 10 });
        assert_eq!(Enabled::Enabled, m.enabled);
        let m = apply(m, &chord(Target::Root(0), "a"));
        assert_eq!("zaX", vis(&m));
    }
}

// ===========================================================================
// Second feature module: tap-hold (construction oracle)
// ===========================================================================
//
// Demonstrates the state-machine harness generalising beyond zippychord, and is
// the seam toward the real goal — *interaction* testing (see ZIPPY_PBT_NOTES.md).
//
// Two-oracle recap: zippychord splits its oracle (the `ChordExpansion`
// transition carries the expansion; the reference carries placement). Tap-hold
// here uses the other half on its own — a pure **construction oracle**. Each
// transition is a gesture kept in the *unambiguous timing interior*: released
// well before the hold timeout (=> tap) or held well past it (=> hold). So the
// expected output is known by construction with NO timing model — the same
// "stay inside the deadline" trick the chord generator uses, applied to the
// tap/hold decision boundary instead of the chord deadline.
//
// Observable: the normalised output **event stream** — the ordered ↓/↑ of output
// keys (`event_seq`), shared with the zippychord test. Timing is intentionally
// not pinned (it is impl detail); only the key-press order is asserted.
//
// Why tap-hold is the chosen second feature: it is exactly the construct the
// zippychord PBT is blind to. The PBT builds its SUT from a trivial passthrough
// layout, so layout output reaches zippychord immediately and identically
// regardless of press order; once a chord-participating key is a tap-hold (or
// layer) key the layout *delays* that key's tap output by an order/timing-
// dependent amount, which is where the known press-order bugs live. Hosting
// tap-hold in this harness is the prerequisite for generating a keymap where a
// single key is both a tap-hold action and a chord participant (the interaction
// the construction oracles can set up but only the invariants can judge).

const TH_INPUTS: &[char] = &['a', 'b', 'c'];
const TH_TAP_OUTS: &[char] = &['d', 'e', 'f'];
const TH_HOLD_OUTS: &[char] = &['x', 'y', 'z'];
// Fixed timeouts. tap=0 (eager tap) keeps the tap path simple; hold=200 is the
// decision boundary the gestures stay well clear of in both directions.
const TH_TAP_TIMEOUT: u16 = 0;
const TH_HOLD_TIMEOUT: u16 = 200;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ThKey {
    input: char,
    tap_out: char,
    hold_out: char,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ThModel {
    keys: Vec<ThKey>,
    /// Accumulated expected output stream: (is_down, output char), known by
    /// construction from each gesture's tap/hold branch.
    expected: Vec<(bool, char)>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum ThTransition {
    /// Press key `i` and release it before the hold timeout => tap output.
    Tap(usize),
    /// Press key `i` and hold past the hold timeout, then release => hold output.
    Hold(usize),
    /// Pure idle; emits nothing.
    Idle(u16),
}

impl ThModel {
    fn cfg_string(&self) -> String {
        let src = self
            .keys
            .iter()
            .map(|k| k.input.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let layer = self
            .keys
            .iter()
            .map(|k| {
                format!(
                    "(tap-hold {TH_TAP_TIMEOUT} {TH_HOLD_TIMEOUT} {} {})",
                    k.tap_out, k.hold_out
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        format!("(defsrc {src})(deflayer base {layer})")
    }
}

/// Normalise an output event string to the ordered (is_down, char) stream,
/// dropping timing. Output keys are single letters here, so `key_to_char`
/// decodes them directly. Shared observable with the zippychord net-text oracle.
fn event_seq(events: &str) -> Vec<(bool, char)> {
    let mut v = Vec::new();
    for tok in events.split_whitespace() {
        if let Some(name) = tok.strip_prefix("out:↓") {
            if let Some(c) = key_to_char(name) {
                v.push((true, c));
            }
        } else if let Some(name) = tok.strip_prefix("out:↑") {
            if let Some(c) = key_to_char(name) {
                v.push((false, c));
            }
        }
    }
    v
}

pub struct ThRef;

impl ReferenceStateMachine for ThRef {
    type State = ThModel;
    type Transition = ThTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        (1usize..=TH_INPUTS.len())
            .prop_map(|n| ThModel {
                keys: (0..n)
                    .map(|i| ThKey {
                        input: TH_INPUTS[i],
                        tap_out: TH_TAP_OUTS[i],
                        hold_out: TH_HOLD_OUTS[i],
                    })
                    .collect(),
                expected: vec![],
            })
            .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let n = state.keys.len();
        let idxs: Vec<usize> = (0..n).collect();
        let tap = proptest::sample::select(idxs.clone()).prop_map(ThTransition::Tap);
        let hold = proptest::sample::select(idxs).prop_map(ThTransition::Hold);
        let idle = (1u16..=5).prop_map(ThTransition::Idle);
        prop_oneof![4 => tap, 4 => hold, 1 => idle].boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            ThTransition::Tap(i) => {
                let c = state.keys[*i].tap_out;
                state.expected.push((true, c));
                state.expected.push((false, c));
            }
            ThTransition::Hold(i) => {
                let c = state.keys[*i].hold_out;
                state.expected.push((true, c));
                state.expected.push((false, c));
            }
            ThTransition::Idle(_) => {}
        }
        state
    }

    fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
        // Guard shrinking: the dictionary (key count) can shrink independently of
        // a transition's stored index, so reject indices that fell out of range.
        match transition {
            ThTransition::Tap(i) | ThTransition::Hold(i) => *i < state.keys.len(),
            ThTransition::Idle(_) => true,
        }
    }
}

pub struct ThSut {
    kanata: Kanata,
    _guard: MutexGuard<'static, ()>,
}

impl Drop for ThSut {
    fn drop(&mut self) {
        crate::PRESSED_KEYS.lock().clear();
    }
}

impl ThSut {
    fn press(&mut self, c: char) {
        let o = osc_of(c);
        self.kanata
            .handle_input_event(&KeyEvent::new(o, KeyValue::Press))
            .unwrap();
        pressed_insert(o);
    }
    fn release(&mut self, c: char) {
        let o = osc_of(c);
        self.kanata
            .handle_input_event(&KeyEvent::new(o, KeyValue::Release))
            .unwrap();
        pressed_remove(o);
    }
    fn tick(&mut self, ms: u16) {
        self.kanata.tick_ms(ms as u128, &None).unwrap();
    }
}

impl StateMachineTest for ThSut {
    type SystemUnderTest = ThSut;
    type Reference = ThRef;

    fn init_test(ref_state: &ThModel) -> Self::SystemUnderTest {
        let guard = cfg_parse_guard();
        crate::PRESSED_KEYS.lock().clear();
        let kanata = Kanata::new_from_str(&ref_state.cfg_string(), FxHashMap::default())
            .expect("generated tap-hold cfg must parse");
        ThSut {
            kanata,
            _guard: guard,
        }
    }

    fn apply(
        mut state: Self::SystemUnderTest,
        ref_state: &ThModel,
        transition: ThTransition,
    ) -> Self::SystemUnderTest {
        match &transition {
            ThTransition::Tap(i) => {
                let c = ref_state.keys[*i].input;
                state.press(c);
                state.tick(5); // released well before hold timeout => tap
                state.release(c);
                state.tick(TH_HOLD_TIMEOUT + 50); // settle past the boundary
            }
            ThTransition::Hold(i) => {
                let c = ref_state.keys[*i].input;
                state.press(c);
                state.tick(TH_HOLD_TIMEOUT + 5); // held past hold timeout => hold
                state.release(c);
                state.tick(50);
            }
            ThTransition::Idle(ms) => {
                state.tick(*ms);
            }
        }
        let raw = state.kanata.kbd_out.outputs.events.join(" ");
        // Same shared catalog as the zippychord slice, selected by this slice's
        // components: the output stream and the layout/layer resolution state.
        let present = capset(&[Cap::OutputKeyState, Cap::LayoutState]);
        let quiescent = crate::PRESSED_KEYS.lock().is_empty();
        // No VisibleText component here, so the text-replay invariants
        // (no_redundant_prefix_delete / no_delete_into_void) are deselected; the
        // per-step fields are unused and left empty.
        let ctx = InvCtx {
            events: &raw,
            step_events: "",
            prev_text: "",
            quiescent,
            corrective: false,
        };
        if let Err((id, e)) = run_invariants(&present, &ctx) {
            panic!(
                "invariant `{id}` violated: {e}\n  transition: {transition:?}\n  cfg: {}\n  raw: {raw}",
                ref_state.cfg_string(),
            );
        }
        // Construction oracle: the accumulated output stream must match exactly.
        let got = event_seq(&raw);
        assert_eq!(
            ref_state.expected,
            got,
            "\n  transition: {:?}\n  cfg: {}\n  raw: {}",
            transition,
            ref_state.cfg_string(),
            raw
        );
        state
    }
}

prop_state_machine_persisted! {
    #![proptest_config(Config { cases: 256, .. Config::default() })]
    #[test]
    fn taphold_state_machine(sequential 1..16 => ThSut);
}

// ===========================================================================
// Interaction prototype: tap-hold x zippychord, judged by a determinism oracle
// ===========================================================================
//
// The two feature modules above each predict their isolated output. Their
// *interaction* is where the construction oracles run out: when a single key is
// both a tap-hold action and a zippychord chord participant, the layout delays
// that key's tap output by an order/timing-dependent amount, and the combined
// output is no longer a pure function of the gesture that either module can
// state. The framework still tests it — with a *metamorphic* oracle that needs
// no prediction: a chord is a set, so pressing its keys in either micro-order is
// the same physical gesture and MUST produce the same visible text.
//
// This is the harness reproduction of the press-order bug (the pinned regression
// `zippychord_sim_tests::sim_zippy_taphold_chord_press_order_dependent`): space is
// a 200ms tap-hold thumb key, the chord is leading-space ` n`->`no`, and
// `n`-first vs `space`-first used to diverge. The test asserts the *intended*
// invariant (a chord is a set ⇒ press order must not change the output). It is now
// GREEN: the bug is fixed by freezing the zippychord chord deadline while the
// layout is still deferring a tap-hold decision (see `zchd_tick`). It guards
// exactly the deferred interaction dimension this prototype exists to reach.
fn sim_zippy_file(cfg: &str, input: &str, content: &str) -> String {
    let mut fc = FxHashMap::default();
    fc.insert("file".to_string(), content.to_string());
    super::simulate_with_file_content(cfg, input, fc)
}

proptest! {
    #![proptest_config(Config { cases: 64, .. Config::default() })]
    #[test]
    fn interaction_taphold_zippy_order_independent(
        deadline in 10u16..=80,
        hold_gap in 5u16..=40,
    ) {
        // `spc` is a tap-hold thumb key (its tap output is delayed); it also
        // participates in the leading-space chord ` n`->`no`. `n` is plain.
        let cfg = format!(
            "(defsrc spc n)\
             (deflayer base (tap-hold 200 200 spc (layer-while-held l2)) n)\
             (deflayer l2 spc n)\
             (defzippy file on-first-press-chord-deadline {deadline} \
              idle-reactivate-time 100 smart-space full)"
        );
        let content = "\n n\tno\n";

        let mut texts = Vec::new();
        for input in [
            format!("d:spc d:n t:{hold_gap} u:spc u:n t:300"),
            format!("d:n d:spc t:{hold_gap} u:n u:spc t:300"),
        ] {
            let raw = sim_zippy_file(&cfg, &input, content);
            // Net text is blind to OS key coalescing; the key-state invariants are not.
            let ctx = InvCtx {
                events: &raw,
                quiescent: true,
                step_events: "",
                prev_text: "",
                corrective: false,
            };
            if let Err((id, e)) = run_invariants(&capset(&[Cap::OutputKeyState]), &ctx) {
                prop_assert!(false, "invariant `{}` violated: {}\n  input: {}\n  raw: {}", id, e, input, raw);
            }
            texts.push(net_text(&raw));
        }
        let (space_first, n_first) = (&texts[0], &texts[1]);

        // A chord is a set: the two press orders are the same physical gesture
        // and must yield the same visible text.
        prop_assert_eq!(
            &space_first, &n_first,
            "press-order changed the chord output (deadline={}, hold_gap={}): \
             space-first={:?} n-first={:?}",
            deadline, hold_gap, space_first, n_first
        );
    }
}

// ---------------------------------------------------------------------------
// Catalog selection self-tests: guard against a slice going green only because
// every property touching its weak spot was deselected. Assert each slice's
// selected set is non-empty and as expected, no invariant has an empty positive
// footprint, and a narrow slice's set is a subset of a wider one's.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod catalog_selection_tests {
    use super::*;

    // The component sets each live slice declares (kept in sync with the SUTs).
    // The coupled `Sut` hosts zippy + tap-hold over one keymap, so it declares all
    // four; the standalone `ThSut` is tap-hold only.
    fn coupled_caps() -> CapSet {
        capset(&[
            Cap::OutputKeyState,
            Cap::VisibleText,
            Cap::ZippyState,
            Cap::LayoutState,
        ])
    }
    fn taphold_caps() -> CapSet {
        capset(&[Cap::OutputKeyState, Cap::LayoutState])
    }

    #[test]
    fn no_invariant_has_empty_positive_footprint() {
        for inv in INVARIANTS {
            assert!(
                !inv.needs_pos.is_empty(),
                "invariant `{}` observes nothing real (empty positive footprint)",
                inv.id
            );
        }
    }

    #[test]
    fn each_slice_selects_nonempty_expected() {
        for (name, caps) in [("coupled", coupled_caps()), ("taphold", taphold_caps())] {
            let ids = selected_ids(&caps);
            assert!(!ids.is_empty(), "slice `{name}` selected no invariants");
            assert!(
                ids.contains(&"no_double_press"),
                "slice `{name}` must select the universal key-state invariant"
            );
        }
    }

    #[test]
    fn empty_slice_selects_nothing() {
        // No components present => no output to judge => nothing selected.
        assert!(selected_ids(&capset(&[])).is_empty());
    }

    #[test]
    fn planted_violation_is_caught_when_selected_and_honestly_skipped_when_absent() {
        // A double-press the key-state invariant must reject.
        let bad = InvCtx {
            events: "out:↓A out:↓A",
            quiescent: true,
            corrective: false,
            step_events: "",
            prev_text: "",
        };
        // Selected (OutputKeyState present) => caught with teeth.
        assert!(
            run_invariants(&coupled_caps(), &bad).is_err(),
            "selected key-state invariant failed to catch a planted double-press"
        );
        // Absent (no OutputKeyState) => the invariant is *deselected*, so the run
        // is vacuously ok. This is honest non-selection, NOT a stubbed/faked pass:
        // a slice without the output-stream component genuinely cannot judge it.
        assert!(run_invariants(&capset(&[Cap::VisibleText]), &bad).is_ok());
    }

    #[test]
    fn planted_dangling_key_is_caught_only_at_quiescence() {
        // A held key with no release. At rest it is a clean-release violation;
        // mid-gesture (not quiescent) a held key is legitimate, so it is allowed.
        let held = "out:↓A";
        let at_rest = InvCtx {
            corrective: false,
            events: held,
            quiescent: true,
            step_events: "",
            prev_text: "",
        };
        let mid_gesture = InvCtx {
            corrective: false,
            events: held,
            quiescent: false,
            step_events: "",
            prev_text: "",
        };
        assert!(
            run_invariants(&coupled_caps(), &at_rest).is_err(),
            "clean_release failed to catch a key still held at rest"
        );
        assert!(
            run_invariants(&coupled_caps(), &mid_gesture).is_ok(),
            "a key held mid-gesture must not be flagged"
        );
    }

    #[test]
    fn redundant_prefix_delete_detector_flags_eager_echo_waste() {
        // Echoed "a", then the chord backspaces it and retypes "abc" — the shared
        // prefix "a" was deleted and retyped (the real zippychord echo waste). Net
        // text is the correct "abc", so the net-text oracle is blind; the detector
        // sees the 1 redundant delete.
        let wasteful = "out:↓a out:↑a out:↓BSpace out:↑BSpace \
                        out:↓a out:↑a out:↓b out:↑b out:↓c out:↑c";
        assert_eq!(
            1,
            redundant_prefix_deletes("", wasteful),
            "detector failed to flag an echoed-prefix delete-and-retype"
        );
    }

    #[test]
    fn necessary_delete_is_not_redundant_and_void_is_caught() {
        // Replacing "b" with a *different* char "c" is necessary, not redundant.
        let necessary = "out:↓a out:↑a out:↓b out:↑b out:↓BSpace out:↑BSpace out:↓c out:↑c";
        assert_eq!(0, redundant_prefix_deletes("", necessary));

        // A backspace on an empty buffer deletes into the void — a legality
        // violation the live catalog must still catch.
        let into_void = "out:↓BSpace out:↑BSpace";
        let bad = InvCtx {
            corrective: false,
            events: into_void,
            quiescent: true,
            step_events: into_void,
            prev_text: "",
        };
        assert!(
            run_invariants(&coupled_caps(), &bad).is_err(),
            "no_delete_into_void failed to catch a backspace on an empty buffer"
        );
    }

    #[test]
    fn disabling_an_invariant_skips_it() {
        // The env-var disable list parses and is honored by the filtered runner.
        // Tested via the pure helpers (not by mutating the process env, which would
        // race other tests).
        assert_eq!(
            parse_disabled_list(" no_double_press , , no_delete_into_void "),
            ["no_double_press", "no_delete_into_void"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        );
        // Press A twice, release once: violates ONLY no_double_press (the key is
        // released, so clean_release is satisfied; no text ops, so the replay
        // invariants pass). Disabling no_double_press must flip the run to ok.
        let double_press = InvCtx {
            corrective: false,
            events: "out:↓A out:↓A out:↑A",
            quiescent: true,
            step_events: "",
            prev_text: "",
        };
        // Selected and not disabled => caught.
        assert!(run_invariants_filtered(&coupled_caps(), &double_press, &BTreeSet::new()).is_err());
        // Disabled => skipped, run is ok despite the planted double-press.
        let disabled = parse_disabled_list("no_double_press");
        assert!(run_invariants_filtered(&coupled_caps(), &double_press, &disabled).is_ok());
    }

    #[test]
    fn coincidental_tail_match_is_not_redundant() {
        // Regression for a false positive: replacing "bcbb" (peak "bcbbc" after an
        // eager key) with " aab". The two share NO common prefix (' ' vs 'b'), but
        // both happen to have 'b' at index 3. In a backspace-only model you cannot
        // keep index 3 without keeping 0..2, so deleting it is NECESSARY, not waste.
        // The detector must measure the common prefix, not per-position coincidence.
        let stream = "out:↓C out:↑C \
                      out:↓BSpace out:↑BSpace out:↓BSpace out:↑BSpace out:↓BSpace out:↑BSpace \
                      out:↓BSpace out:↑BSpace out:↓BSpace out:↑BSpace \
                      out:↓Space out:↑Space out:↓A out:↑A out:↓A out:↑A out:↓B out:↑B";
        assert_eq!(
            0,
            redundant_prefix_deletes("bcbb", stream),
            "coincidental tail match wrongly counted as a redundant prefix delete"
        );
    }

    #[test]
    fn output_only_slice_is_subset_of_feature_slices() {
        // The universal read-only slice's selection must be a subset of any
        // richer slice's (adding components can only add invariants).
        let base = selected_ids(&capset(&[Cap::OutputKeyState]));
        for caps in [coupled_caps(), taphold_caps()] {
            let wide: BTreeSet<_> = selected_ids(&caps).into_iter().collect();
            assert!(
                base.iter().all(|id| wide.contains(id)),
                "narrowing changed selection non-monotonically"
            );
        }
    }

    #[test]
    fn coupled_slice_subsumes_standalone_taphold_catalog() {
        // The deletion safety-gate for the standalone `taphold_state_machine`:
        // the coupled slice must select at least every catalog invariant the
        // standalone does. It does (LayoutState ⊆ coupled caps). NOTE the
        // standalone is nonetheless KEPT — its teeth are not in the catalog but in
        // its distinct observable (the lower-level event stream, `event_seq`) and
        // its tap≠self coverage, which the coupled net-text model does not provide.
        // If those are ever folded into the coupled model, this gate licenses the
        // deletion.
        let coupled: BTreeSet<_> = selected_ids(&coupled_caps()).into_iter().collect();
        for id in selected_ids(&taphold_caps()) {
            assert!(
                coupled.contains(id),
                "coupled slice does not subsume standalone catalog invariant `{id}`"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// `chord-min-overlap` on physical key times: a chord fires when its own keys were held
// together for long enough, whatever the layout delays and whichever other key is released.
// ---------------------------------------------------------------------------

const OVERLAP_CHORDS: &str = "\nou\tyou\n n\tno\nth\tthe\nth s\tthese\nnr\tnor\nnrt\tnorth\n";
const OVERLAP_KEYS: &[char] = &['o', 'u', 'n', 'r', 't', 'h', 's', ' '];

fn overlap_cfg(taphold: &[char], min_overlap: Option<u8>) -> String {
    let keys: String = OVERLAP_KEYS
        .iter()
        .map(|&k| {
            let name = key_token(k);
            if taphold.contains(&k) {
                format!(" (tap-hold 200 200 {name} rctl)")
            } else {
                format!(" {name}")
            }
        })
        .collect();
    let src: String = OVERLAP_KEYS
        .iter()
        .map(|&k| format!(" {}", key_token(k)))
        .collect();
    let overlap = min_overlap.map_or(String::new(), |p| format!("chord-min-overlap {p}"));
    format!(
        "(defsrc lsft{src})(deflayer base lsft{keys})(defzippy file \
         on-first-press-chord-deadline 50 followup-chord-deadline 300 \
         idle-reactivate-time 100 smart-space full {overlap})"
    )
}

fn key_token(c: char) -> String {
    if c == ' ' { "spc".into() } else { c.into() }
}

/// Ticks a chord must be held after its last press to reach `percent` overlap.
pub(super) fn overlap_ms(spread: u32, percent: u8) -> u32 {
    let p = u32::from(percent);
    (spread * p).div_ceil(100 - p)
}

/// One chord gesture, optionally while the key of an earlier followup is still held and
/// with shift released at any time after the last press.
#[derive(Clone, Debug)]
struct OverlapCase {
    taphold: Vec<char>,
    min_overlap: Option<u8>,
    chord: (&'static str, &'static str),
    gesture: ChordGesture,
    /// `(press before the chord, release after its last press)` of the followup key `s`.
    foreign: Option<(u32, u32)>,
    /// Release after the last press.
    shift: Option<u32>,
    /// Press of `h`, which no chord here takes, after the last press and before any release.
    next: Option<u32>,
}

fn arb_overlap_case() -> impl Strategy<Value = OverlapCase> {
    (
        prop::sample::subsequence(OVERLAP_KEYS, 0..=OVERLAP_KEYS.len()),
        prop::option::weighted(0.8, 1u8..=85),
        prop::sample::select(&[("ou", "you"), (" n", "no"), ("nr", "nor")][..]),
        arb_chord_gesture(2),
        1u16..=80,
        prop::option::of((3u32..=12, 1u32..=60)),
        prop::option::of(1u32..=60),
        prop::option::of(1u32..=80),
    )
        .prop_map(
            |(taphold, min_overlap, chord, mut gesture, hold, foreign, shift, next)| {
                gesture.hold = hold;
                OverlapCase {
                    taphold,
                    min_overlap,
                    chord,
                    gesture: gesture.with_distinct_times(),
                    foreign,
                    shift,
                    // `nr` waits for `nrt`, so there `h` is typing whatever the overlap.
                    next: next.filter(|&n| n < u32::from(hold) && chord.0 != "nr"),
                }
            },
        )
}

impl OverlapCase {
    /// The sim and the output keys it must produce.
    fn sim_and_keys(&self) -> (String, Vec<String>) {
        let name = |k: char| key_token(k);
        let mut tl = Timeline::new();
        let mut start = GESTURE_IDLE_MS;
        let mut typed = String::new();
        if self.foreign.is_some() {
            tl = vec![
                (start, true, name('t')),
                (start + 1, true, name('h')),
                (start + 30, false, name('t')),
                (start + 31, false, name('h')),
            ];
            start += 100;
            typed.push_str("these ");
        }
        let keys: Vec<char> = self.chord.0.chars().collect();
        let names: Vec<String> = keys.iter().map(|&k| name(k)).collect();
        tl.extend(chord_timeline(&names, &self.gesture, start).0);
        let last_press = start + u32::from(*self.gesture.press_offsets.last().unwrap());
        let mut first_press = start;
        if let Some((before, after)) = self.foreign {
            first_press = start - before;
            tl.push((first_press, true, name('s')));
            tl.push((last_press + after, false, name('s')));
        }
        if let Some(after) = self.shift {
            tl.push((start - 1, true, "lsft".into()));
            tl.push((last_press + after, false, "lsft".into()));
        }
        if let Some(after) = self.next {
            tl.push((last_press + after, true, name('h')));
            tl.push((last_press + after + 60, false, name('h')));
        }
        let co_held = self.next.unwrap_or(u32::from(self.gesture.hold));
        let fires = self
            .min_overlap
            .is_none_or(|p| co_held >= overlap_ms(last_press - first_press, p));
        let shifted_if = |shift: bool, c: char| {
            if shift {
                format!("S-{}", sim_key_name(c))
            } else {
                sim_key_name(c)
            }
        };
        let shifted = |c| shifted_if(self.shift.is_some(), c);
        let mut want: Vec<String> = typed.chars().map(sim_key_name).collect();
        if fires {
            let mut out = self.chord.1.chars();
            want.push(shifted(out.next().unwrap()));
            want.extend(out.map(sim_key_name));
            want.push(sim_key_name(' '));
        } else {
            want.extend(self.gesture.press_order.iter().map(|&i| shifted(keys[i])));
        }
        if let Some(next) = self.next {
            want.push(shifted_if(self.shift.is_some_and(|s| s > next), 'h'));
        }
        (timeline_to_sim(tl, GESTURE_IDLE_MS), want)
    }
}

fn sim_key_name(c: char) -> String {
    if c == ' ' {
        "Space".into()
    } else {
        c.to_ascii_uppercase().into()
    }
}

fn check_overlap_output(cfg: &str, sim: &str, want: &[String]) -> Result<(), String> {
    let raw = sim_zippy_file(cfg, sim, OVERLAP_CHORDS);
    let ctx = InvCtx {
        events: &raw,
        quiescent: true,
        step_events: "",
        prev_text: "",
        corrective: false,
    };
    run_invariants(&capset(&[Cap::OutputKeyState]), &ctx)
        .map_err(|(id, e)| format!("invariant `{id}` violated: {e}\n  sim: {sim}\n  {cfg}"))?;
    let got = net_keys(&raw);
    (got == want)
        .then_some(())
        .ok_or_else(|| format!("want {want:?}\n  got {got:?}\n  sim: {sim}\n  {cfg}"))
}

/// `(tap-hold keys, sim, text with the option at 50, text without it)`.
const OVERLAP_EXAMPLES: &[(&[char], &str, &str, &str)] = &[
    (
        &['o'],
        "t:500 d:u t:20 d:o t:60 u:o t:3 u:u t:500",
        "you ",
        "you ",
    ),
    (
        &[' '],
        "t:500 d:n t:20 d:spc t:60 u:spc t:3 u:n t:500",
        "no ",
        "no ",
    ),
    // a tap-hold key first: both presses reach zippy together
    (
        &[' '],
        "t:500 d:spc t:150 d:n t:3 u:spc t:60 u:n t:500",
        " n",
        "no ",
    ),
    (
        &[],
        "t:500 d:t d:h t:30 u:t u:h t:60 d:s t:15 d:n t:15 d:r t:5 u:s t:100 u:n u:r t:500",
        "these nor ",
        "these nor ",
    ),
    (
        &[],
        "t:500 d:lsft t:10 d:o t:20 d:u t:5 u:lsft t:60 u:o u:u t:500",
        "You ",
        "You ",
    ),
];

#[test]
fn zippy_overlap_uses_physical_key_times() {
    let mut failed = Vec::new();
    for (taphold, sim, on, off) in OVERLAP_EXAMPLES {
        for (percent, text) in [(Some(50), on), (None, off)] {
            let want: Vec<String> = text
                .chars()
                .map(|c| {
                    let shift = if c.is_ascii_uppercase() { "S-" } else { "" };
                    format!("{shift}{}", sim_key_name(c))
                })
                .collect();
            failed.extend(check_overlap_output(&overlap_cfg(taphold, percent), sim, &want).err());
        }
    }
    let mut runner = proptest::test_runner::TestRunner::new(Config {
        cases: 512,
        failure_persistence: None,
        ..Config::default()
    });
    let random = runner.run(&arb_overlap_case(), |c| {
        let (sim, want) = c.sim_and_keys();
        check_overlap_output(&overlap_cfg(&c.taphold, c.min_overlap), &sim, &want)
            .map_err(TestCaseError::fail)
    });
    failed.extend(random.err().map(|e| e.to_string()));
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
