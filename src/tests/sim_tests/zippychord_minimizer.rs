//! Reduces a zippychord config (`.kbd` + chord file) that reproduces a bug to a
//! minimal repro. Proptest shrinks a keep-mask over the config's reduction units.
//!
//! The predicate requires the exact outputs captured from the full config, not
//! just any divergence, so the shrinker cannot delete the chord under test.

use crate::oskbd::{KeyEvent, KeyValue};
use crate::tests::cfg_parse_guard;
use crate::{Kanata, str_to_oscode};
use kanata_parser::cfg::sexpr::{SExpr, Spanned, parse};
use kanata_parser::cfg::zch_file_lines;
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};
use rustc_hash::FxHashMap;
use std::sync::MutexGuard;

/// Like the sim harness, a press or release does not tick, so timing matches sim repros.
#[derive(Clone, Debug)]
enum Gesture {
    Press(String),
    Release(String),
    Repeat(String),
    Tick(u128),
}

fn osc_of(tok: &str) -> crate::OsCode {
    str_to_oscode(tok).unwrap_or_else(|| panic!("no oscode for key token {tok:?}"))
}

fn pressed_insert(_osc: crate::OsCode) {
    #[cfg(not(all(target_os = "windows", not(feature = "interception_driver"))))]
    crate::PRESSED_KEYS.lock().insert(_osc);
    #[cfg(all(target_os = "windows", not(feature = "interception_driver")))]
    crate::PRESSED_KEYS
        .lock()
        .insert(_osc, web_time::Instant::now());
}

fn feed(k: &mut Kanata, ev: &Gesture) {
    match ev {
        Gesture::Tick(ms) => {
            k.tick_ms(*ms, &None).unwrap();
        }
        Gesture::Press(tok) => {
            let o = osc_of(tok);
            k.handle_input_event(&KeyEvent::new(o, KeyValue::Press))
                .unwrap();
            pressed_insert(o);
        }
        Gesture::Release(tok) => {
            let o = osc_of(tok);
            k.handle_input_event(&KeyEvent::new(o, KeyValue::Release))
                .unwrap();
            crate::PRESSED_KEYS.lock().remove(&o);
        }
        Gesture::Repeat(tok) => {
            let o = osc_of(tok);
            k.handle_input_event(&KeyEvent::new(o, KeyValue::Repeat))
                .unwrap();
        }
    }
}

struct RunGuard {
    _g: MutexGuard<'static, ()>,
}
impl Drop for RunGuard {
    fn drop(&mut self) {
        crate::PRESSED_KEYS.lock().clear();
    }
}

/// Returns the net visible text, or `None` if the reduced config does not parse.
fn run_gesture(file_name: &str, kbd: &str, tsv: &str, gesture: &[Gesture]) -> Option<String> {
    let guard = cfg_parse_guard();
    crate::PRESSED_KEYS.lock().clear();
    let _run_guard = RunGuard { _g: guard };
    let mut fc = FxHashMap::default();
    fc.insert(file_name.to_string(), tsv.to_string());
    let mut k = match Kanata::new_from_str(kbd, fc) {
        Ok(k) => k,
        Err(_) => return None,
    };
    for ev in gesture {
        feed(&mut k, ev);
    }
    Some(super::kanata_proptest::sut_net_text(&k))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChordNode {
    input: String,
    output: String,
    followups: Vec<ChordNode>,
}

/// A line's parent is the earlier line whose input is this input minus its last
/// space-separated token. `SubsetMap` cannot be serialized back to text.
fn parse_tsv(text: &str) -> Vec<ChordNode> {
    struct ArenaNode {
        input: String,
        output: String,
        children: Vec<usize>,
    }
    let mut arena: Vec<ArenaNode> = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    let mut index: FxHashMap<String, usize> = FxHashMap::default();

    let file_lines = zch_file_lines(text).expect("minimizer input must be a valid chord file");
    for fl in file_lines {
        let parent = fl
            .input
            .rsplit_once(' ')
            .and_then(|(prefix, _)| index.get(prefix).copied());
        let idx = arena.len();
        arena.push(ArenaNode {
            input: fl.input.to_string(),
            output: fl.output.to_string(),
            children: Vec::new(),
        });
        match parent {
            Some(p) => arena[p].children.push(idx),
            None => roots.push(idx),
        }
        index.entry(fl.input.to_string()).or_insert(idx);
    }

    fn build(arena: &[ArenaNodeRef], idx: usize) -> ChordNode {
        ChordNode {
            input: arena[idx].0.clone(),
            output: arena[idx].1.clone(),
            followups: arena[idx].2.iter().map(|&c| build(arena, c)).collect(),
        }
    }
    type ArenaNodeRef = (String, String, Vec<usize>);
    let flat: Vec<ArenaNodeRef> = arena
        .into_iter()
        .map(|n| (n.input, n.output, n.children))
        .collect();
    roots.iter().map(|&r| build(&flat, r)).collect()
}

fn emit_chord(n: &ChordNode, lines: &mut Vec<String>) {
    lines.push(format!("{}\t{}", n.input, n.output));
    for c in &n.followups {
        emit_chord(c, lines);
    }
}

fn serialize_tsv(roots: &[ChordNode], keep: &[bool]) -> String {
    let mut lines = Vec::new();
    for (i, r) in roots.iter().enumerate() {
        if keep[i] {
            emit_chord(r, &mut lines);
        }
    }
    format!("\n{}\n", lines.join("\n"))
}

#[derive(Clone)]
struct FormModel {
    head: String,
    sexprs: Vec<SExpr>,
    span_start: usize,
    span_end: usize,
}

fn head_of(sexprs: &[SExpr]) -> String {
    match sexprs.first() {
        Some(SExpr::Atom(a)) => a.t.clone(),
        _ => String::new(),
    }
}

fn parse_kbd(text: &str) -> Vec<FormModel> {
    let tops = parse(text, "min.kbd").expect("kbd must lex into s-expressions");
    tops.into_iter()
        .map(|top| FormModel {
            head: head_of(&top.t),
            sexprs: top.t,
            span_start: top.span.start(),
            span_end: top.span.end(),
        })
        .collect()
}

fn defzippy_file_name(forms: &[FormModel]) -> String {
    forms
        .iter()
        .find(|f| f.head == "defzippy")
        .and_then(|f| match f.sexprs.get(1) {
            Some(SExpr::Atom(a)) => Some(a.t.trim_matches('"').to_string()),
            _ => None,
        })
        .expect("config must have a (defzippy <file> ...) form")
}

/// The inner element replaces the whole action, so the deflayer keeps its length.
fn collapse_inner_index(list: &Spanned<Vec<SExpr>>) -> Option<usize> {
    let head = match list.t.first() {
        Some(SExpr::Atom(a)) => a.t.as_str(),
        _ => return None,
    };
    let idx = match head {
        "tap-hold" | "tap-hold-press" | "tap-hold-release" | "tap-hold-except-keys" => 3,
        "multi" => 1,
        "one-shot" => 2,
        "fork" => 1,
        _ => return None,
    };
    (list.t.len() > idx).then_some(idx)
}

/// One keep-mask bit: `true` keeps the unit, `false` applies the reduction.
#[derive(Clone, Debug)]
enum ConfigUnit {
    DropForm {
        form: usize,
    },
    DropZippyOption {
        form: usize,
        name: String,
    },
    Collapse {
        form: usize,
        elem: usize,
        inner: usize,
    },
    /// Also drops the root's followups.
    DropChord {
        root: usize,
    },
}

/// Drops that break references are left to the parser to reject.
fn build_units(forms: &[FormModel], num_roots: usize) -> Vec<ConfigUnit> {
    let mut units = Vec::new();
    let mut first_deflayer_seen = false;
    for (i, f) in forms.iter().enumerate() {
        match f.head.as_str() {
            "defsrc" => {}
            "defzippy" => {
                let mut j = 2;
                while j + 1 < f.sexprs.len() {
                    if let SExpr::Atom(a) = &f.sexprs[j]
                        && a.t != "output-character-mappings"
                    {
                        units.push(ConfigUnit::DropZippyOption {
                            form: i,
                            name: a.t.clone(),
                        });
                    }
                    j += 2;
                }
            }
            "deflayer" => {
                if first_deflayer_seen {
                    units.push(ConfigUnit::DropForm { form: i });
                } else {
                    first_deflayer_seen = true;
                }
                for (e, el) in f.sexprs.iter().enumerate().skip(2) {
                    if let SExpr::List(l) = el
                        && let Some(inner) = collapse_inner_index(l)
                    {
                        units.push(ConfigUnit::Collapse {
                            form: i,
                            elem: e,
                            inner,
                        });
                    }
                }
            }
            _ => units.push(ConfigUnit::DropForm { form: i }),
        }
    }
    for root in 0..num_roots {
        units.push(ConfigUnit::DropChord { root });
    }
    units
}

fn drop_zippy_option(sexprs: &mut Vec<SExpr>, name: &str) {
    let mut i = 2;
    while i + 1 < sexprs.len() {
        if let SExpr::Atom(a) = &sexprs[i]
            && a.t == name
        {
            sexprs.drain(i..i + 2);
            return;
        }
        i += 2;
    }
}

fn collapse_elem(sexprs: &mut [SExpr], elem: usize, inner: usize) {
    if let SExpr::List(l) = &sexprs[elem] {
        sexprs[elem] = l.t[inner].clone();
    }
}

fn debug_form(sexprs: &[SExpr]) -> String {
    let inner = sexprs
        .iter()
        .map(|s| format!("{s:?}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!("({inner})")
}

#[derive(Clone, Debug)]
struct ClusterTiming {
    gap: u128,
    hold: u128,
    relgap: u128,
    settle: u128,
}

/// All keys are pressed in `order` before any release, then released in the same order.
fn cluster_gesture(order: &[String], t: &ClusterTiming) -> Vec<Gesture> {
    let mut g = Vec::new();
    for (i, tok) in order.iter().enumerate() {
        if i > 0 {
            g.push(Gesture::Tick(t.gap));
        }
        g.push(Gesture::Press(tok.clone()));
    }
    g.push(Gesture::Tick(t.hold));
    for (i, tok) in order.iter().enumerate() {
        if i > 0 {
            g.push(Gesture::Tick(t.relgap));
        }
        g.push(Gesture::Release(tok.clone()));
    }
    g.push(Gesture::Tick(t.settle));
    g
}

fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut res = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let head = rest.remove(i);
        for mut tail in permutations(&rest) {
            tail.insert(0, head.clone());
            res.push(tail);
        }
    }
    res
}

#[derive(Clone)]
enum Predicate {
    Expected {
        trigger: Vec<Gesture>,
        reference: Option<Vec<Gesture>>,
        o_bad: String,
        o_ok: Option<String>,
    },
    /// `expected` is aligned with `permutations(cluster)`.
    Metamorphic {
        cluster: Vec<String>,
        timing: ClusterTiming,
        expected: Vec<String>,
    },
}

struct Captured {
    kbd_text: String,
    tsv_file_name: String,
    forms: Vec<FormModel>,
    tsv_roots: Vec<ChordNode>,
    units: Vec<ConfigUnit>,
    predicate: Predicate,
}

impl Captured {
    fn mask_len(&self) -> usize {
        self.units.len()
    }

    fn reconstruct_config(&self, bits: &[bool]) -> (String, String) {
        // Untouched forms are copied from the source text to keep their comments.
        let mut dropped = vec![false; self.forms.len()];
        let mut mutated = vec![false; self.forms.len()];
        let mut work: Vec<Vec<SExpr>> = self.forms.iter().map(|f| f.sexprs.clone()).collect();
        let mut keep_root = vec![true; self.tsv_roots.len()];

        for (unit, &keep) in self.units.iter().zip(bits) {
            if keep {
                continue;
            }
            match unit {
                ConfigUnit::DropForm { form } => dropped[*form] = true,
                ConfigUnit::DropZippyOption { form, name } => {
                    drop_zippy_option(&mut work[*form], name);
                    mutated[*form] = true;
                }
                ConfigUnit::Collapse { form, elem, inner } => {
                    collapse_elem(&mut work[*form], *elem, *inner);
                    mutated[*form] = true;
                }
                ConfigUnit::DropChord { root } => keep_root[*root] = false,
            }
        }

        let mut kbd = String::new();
        for (i, f) in self.forms.iter().enumerate() {
            if dropped[i] {
                continue;
            }
            if !kbd.is_empty() {
                kbd.push('\n');
            }
            if mutated[i] {
                kbd.push_str(&debug_form(&work[i]));
            } else {
                kbd.push_str(&self.kbd_text[f.span_start..f.span_end]);
            }
        }
        let tsv = serialize_tsv(&self.tsv_roots, &keep_root);
        (kbd, tsv)
    }

    fn reproduces(&self, mask: &[bool]) -> bool {
        let nc = self.units.len();
        let (kbd, tsv) = self.reconstruct_config(&mask[..nc]);
        match &self.predicate {
            Predicate::Expected {
                trigger,
                reference,
                o_bad,
                o_ok,
            } => {
                let fname = &self.tsv_file_name;
                if run_gesture(fname, &kbd, &tsv, trigger).as_deref() != Some(o_bad.as_str()) {
                    return false;
                }
                match (reference, o_ok) {
                    (Some(r), Some(ok)) => {
                        run_gesture(fname, &kbd, &tsv, r).as_deref() == Some(ok.as_str())
                    }
                    _ => true,
                }
            }
            Predicate::Metamorphic {
                cluster,
                timing,
                expected,
            } => {
                for (order, want) in permutations(cluster).iter().zip(expected) {
                    match run_gesture(
                        &self.tsv_file_name,
                        &kbd,
                        &tsv,
                        &cluster_gesture(order, timing),
                    ) {
                        Some(got) if &got == want => {}
                        _ => return false,
                    }
                }
                true
            }
        }
    }
}

/// The first generated mask keeps almost everything, so it reproduces at once.
const BIG: u32 = 1 << 20;
const SEED: [u8; 32] = *b"kanata-zippychord-minimizer-seed";

#[derive(Debug)]
struct Minimized {
    kbd: String,
    tsv: String,
    kept_units: Vec<String>,
}

fn minimize(captured: &Captured) -> Minimized {
    let n = captured.mask_len();

    let all_keep = vec![true; n];
    assert!(
        captured.reproduces(&all_keep),
        "pre-flight: the full config must reproduce the bug (predicate or repro spec is wrong)"
    );

    let strategy = prop::collection::vec(prop_oneof![1 => Just(false), BIG => Just(true)], n..=n);
    let config = Config {
        cases: 64,
        max_shrink_iters: 4096,
        failure_persistence: None,
        ..Config::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &SEED));

    // A failing case is a reproducing config, so proptest shrinks toward the minimum.
    let result = runner.run(&strategy, |mask| {
        if captured.reproduces(&mask) {
            Err(TestCaseError::fail("reproduces"))
        } else {
            Ok(())
        }
    });

    let mask = match result {
        Err(TestError::Fail(_, minimal)) => minimal,
        other => panic!("expected a reproducing minimum from the shrinker, got: {other:?}"),
    };

    let nc = captured.units.len();
    let (kbd, tsv) = captured.reconstruct_config(&mask[..nc]);
    let kept_units = captured
        .units
        .iter()
        .zip(&mask)
        .filter(|(_, keep)| **keep)
        .map(|(u, _)| format!("{u:?}"))
        .collect();
    Minimized {
        kbd,
        tsv,
        kept_units,
    }
}

fn parse_sim_gesture(s: &str) -> Vec<Gesture> {
    let mut g = Vec::new();
    for tok in s.split_whitespace() {
        let (kind, val) = tok.split_once(':').expect("gesture token must be kind:val");
        match kind {
            "t" => g.push(Gesture::Tick(val.parse().expect("tick ms"))),
            "d" => g.push(Gesture::Press(val.to_string())),
            "u" => g.push(Gesture::Release(val.to_string())),
            "r" => g.push(Gesture::Repeat(val.to_string())),
            other => panic!("unknown gesture kind: {other}"),
        }
    }
    g
}

fn build_captured_expected(
    kbd_text: String,
    tsv_text: &str,
    trigger: Vec<Gesture>,
    reference: Option<Vec<Gesture>>,
) -> Captured {
    let forms = parse_kbd(&kbd_text);
    let tsv_file_name = defzippy_file_name(&forms);
    let tsv_roots = parse_tsv(tsv_text);
    let units = build_units(&forms, tsv_roots.len());

    let full_tsv = serialize_tsv(&tsv_roots, &vec![true; tsv_roots.len()]);
    let o_bad = run_gesture(&tsv_file_name, &kbd_text, &full_tsv, &trigger)
        .expect("full config must parse for the trigger gesture");
    let o_ok = reference.as_ref().map(|r| {
        run_gesture(&tsv_file_name, &kbd_text, &full_tsv, r)
            .expect("full config must parse for the reference gesture")
    });
    if let Some(ok) = &o_ok {
        assert_ne!(
            ok, &o_bad,
            "repro spec is wrong: reference and trigger produce the same output (no divergence to preserve)"
        );
    }
    Captured {
        kbd_text,
        tsv_file_name,
        forms,
        tsv_roots,
        units,
        predicate: Predicate::Expected {
            trigger,
            reference,
            o_bad,
            o_ok,
        },
    }
}

fn build_captured_metamorphic(
    kbd_text: String,
    tsv_text: &str,
    cluster: Vec<String>,
    timing: ClusterTiming,
) -> Captured {
    assert!(
        cluster.len() >= 2 && cluster.len() <= 5,
        "metamorphic cluster must have 2..=5 keys (factorial permutations)"
    );
    let forms = parse_kbd(&kbd_text);
    let tsv_file_name = defzippy_file_name(&forms);
    let tsv_roots = parse_tsv(tsv_text);
    let units = build_units(&forms, tsv_roots.len());

    // Capture the exact per-permutation outputs from the FULL config and assert
    // there really is a divergence (the bug); if the orders all agree, the repro
    // spec is wrong — abort rather than emit confidently-wrong output.
    let full_tsv = serialize_tsv(&tsv_roots, &vec![true; tsv_roots.len()]);
    let expected: Vec<String> = permutations(&cluster)
        .iter()
        .map(|order| {
            run_gesture(
                &tsv_file_name,
                &kbd_text,
                &full_tsv,
                &cluster_gesture(order, &timing),
            )
            .expect("full config must parse for every permutation")
        })
        .collect();
    assert!(
        !expected.windows(2).all(|w| w[0] == w[1]),
        "repro spec is wrong: all press orders agree, so there is no divergence to preserve"
    );

    Captured {
        kbd_text,
        tsv_file_name,
        forms,
        tsv_roots,
        units,
        predicate: Predicate::Metamorphic {
            cluster,
            timing,
            expected,
        },
    }
}

static BUILTIN_KBD: &str = "(defsrc spc n)\n\
    (deflayer base (tap-hold 200 200 spc (layer-while-held l2)) n)\n\
    (deflayer l2 spc n)\n\
    (defzippy file on-first-press-chord-deadline 20 idle-reactivate-time 100 smart-space full)";

fn env_ms(name: &str, default: u128) -> u128 {
    std::env::var(name)
        .ok()
        .map(|v| {
            v.parse()
                .unwrap_or_else(|_| panic!("{name} must be a number"))
        })
        .unwrap_or(default)
}

/// Minimizes the config at `KANATA_MIN_KBD` / `KANATA_MIN_TSV`; skipped when unset.
///
/// - `KANATA_MIN_MODE`: `expected` (default) or `metamorphic`
/// - expected: `KANATA_MIN_INPUT` trigger sim string, optional `KANATA_MIN_EXPECTED`
/// - metamorphic: `KANATA_MIN_INPUT` cluster keys (e.g. "spc n"), optional
///   `KANATA_MIN_GAP` / `_HOLD` / `_RELGAP` / `_SETTLE` in ms
/// - `KANATA_MIN_PROBE=1`: print the outputs of the full config and stop
#[test]
fn minimize_external() {
    let Ok(kbd_path) = std::env::var("KANATA_MIN_KBD") else {
        eprintln!("minimize_external: KANATA_MIN_KBD unset; skipping");
        return;
    };
    let tsv_path = std::env::var("KANATA_MIN_TSV").expect("KANATA_MIN_TSV required");
    let kbd_text = std::fs::read_to_string(&kbd_path).expect("read KANATA_MIN_KBD");
    let tsv_text = std::fs::read_to_string(&tsv_path).expect("read KANATA_MIN_TSV");
    let input = std::env::var("KANATA_MIN_INPUT").expect("KANATA_MIN_INPUT required");
    let mode = std::env::var("KANATA_MIN_MODE").unwrap_or_else(|_| "expected".to_string());

    let captured = match mode.as_str() {
        "metamorphic" => {
            let cluster: Vec<String> = input.split_whitespace().map(str::to_string).collect();
            let timing = ClusterTiming {
                gap: env_ms("KANATA_MIN_GAP", 5),
                hold: env_ms("KANATA_MIN_HOLD", 10),
                relgap: env_ms("KANATA_MIN_RELGAP", 5),
                settle: env_ms("KANATA_MIN_SETTLE", 300),
            };

            if std::env::var("KANATA_MIN_PROBE").is_ok() {
                let forms = parse_kbd(&kbd_text);
                let fname = defzippy_file_name(&forms);
                let roots = parse_tsv(&tsv_text);
                let full_tsv = serialize_tsv(&roots, &vec![true; roots.len()]);
                println!("probe: file={fname:?} cluster={cluster:?} timing={timing:?}");
                let run_all = |t: &ClusterTiming| -> Vec<Option<String>> {
                    permutations(&cluster)
                        .iter()
                        .map(|o| run_gesture(&fname, &kbd_text, &full_tsv, &cluster_gesture(o, t)))
                        .collect()
                };
                // KANATA_MIN_SWEEP="gap|hold|relgap:lo:hi" prints each value where orders disagree.
                if let Ok(spec) = std::env::var("KANATA_MIN_SWEEP") {
                    let parts: Vec<&str> = spec.split(':').collect();
                    let (knob, lo, hi) = match parts.as_slice() {
                        [knob, lo, hi] => (
                            *knob,
                            lo.parse::<u128>().unwrap(),
                            hi.parse::<u128>().unwrap(),
                        ),
                        _ => panic!("KANATA_MIN_SWEEP=knob:lo:hi"),
                    };
                    let mut found = 0;
                    for v in lo..=hi {
                        let mut t = timing.clone();
                        match knob {
                            "gap" => t.gap = v,
                            "hold" => t.hold = v,
                            "relgap" => t.relgap = v,
                            other => panic!("unknown sweep knob {other}"),
                        }
                        let outs = run_all(&t);
                        if !outs.windows(2).all(|w| w[0] == w[1]) {
                            println!("  DIVERGE {knob}={v}: {outs:?}");
                            found += 1;
                        }
                    }
                    println!("  sweep done: {found} diverging {knob} value(s) in {lo}..={hi}");
                    return;
                }
                for (order, out) in permutations(&cluster).iter().zip(run_all(&timing)) {
                    println!("  order {order:?} -> {out:?}");
                }
                return;
            }

            build_captured_metamorphic(kbd_text, &tsv_text, cluster, timing)
        }
        "expected" => {
            let trigger = parse_sim_gesture(&input);
            let reference = std::env::var("KANATA_MIN_EXPECTED")
                .ok()
                .map(|s| parse_sim_gesture(&s));

            if std::env::var("KANATA_MIN_PROBE").is_ok() {
                let forms = parse_kbd(&kbd_text);
                let fname = defzippy_file_name(&forms);
                let roots = parse_tsv(&tsv_text);
                let full_tsv = serialize_tsv(&roots, &vec![true; roots.len()]);
                println!("probe expected: file={fname:?}");

                // KANATA_MIN_GRID="k0 k1" prints each distinct output over a timing and order grid.
                if let Ok(keys) = std::env::var("KANATA_MIN_GRID") {
                    let kk: Vec<String> = keys.split_whitespace().map(str::to_string).collect();
                    assert_eq!(kk.len(), 2, "KANATA_MIN_GRID needs exactly 2 keys");
                    let mut seen: std::collections::BTreeMap<String, String> = Default::default();
                    let times = [1u128, 5, 20, 40, 100, 210];
                    for porder in [[0usize, 1], [1, 0]] {
                        for rorder in [[0usize, 1], [1, 0]] {
                            for &gap in &times {
                                for &hold in &times {
                                    for &relgap in &[1u128, 5, 20] {
                                        let p = [&kk[porder[0]], &kk[porder[1]]];
                                        let r = [&kk[rorder[0]], &kk[rorder[1]]];
                                        let g = vec![
                                            Gesture::Press(p[0].clone()),
                                            Gesture::Tick(gap),
                                            Gesture::Press(p[1].clone()),
                                            Gesture::Tick(hold),
                                            Gesture::Release(r[0].clone()),
                                            Gesture::Tick(relgap),
                                            Gesture::Release(r[1].clone()),
                                            Gesture::Tick(300),
                                        ];
                                        let out = run_gesture(&fname, &kbd_text, &full_tsv, &g)
                                            .unwrap_or_else(|| "<parse-fail>".into());
                                        let desc = format!(
                                            "press[{},{}] rel[{},{}] gap={gap} hold={hold} relgap={relgap}",
                                            p[0], p[1], r[0], r[1]
                                        );
                                        seen.entry(out).or_insert(desc);
                                    }
                                }
                            }
                        }
                    }
                    println!("  distinct outputs ({}):", seen.len());
                    for (out, desc) in &seen {
                        println!("    {out:?}  <=  {desc}");
                    }
                    return;
                }

                println!(
                    "  trigger {input:?} -> {:?}",
                    run_gesture(&fname, &kbd_text, &full_tsv, &trigger)
                );
                if let Some(r) = &reference {
                    let rs = std::env::var("KANATA_MIN_EXPECTED").unwrap();
                    println!(
                        "  reference {rs:?} -> {:?}",
                        run_gesture(&fname, &kbd_text, &full_tsv, r)
                    );
                }
                return;
            }

            build_captured_expected(kbd_text, &tsv_text, trigger, reference)
        }
        other => panic!("unknown KANATA_MIN_MODE: {other}"),
    };

    let min = minimize(&captured);
    println!(
        "=== minimized .kbd ===\n{}\n=== minimized .tsv ===\n{}",
        min.kbd, min.tsv
    );
    println!("kept units: {:?}", min.kept_units);
}

// shortcut: no end-to-end minimizer test, because it needs a config with an open bug;
// add one with the next such bug.

#[cfg(test)]
mod tsv_tests {
    use super::*;

    #[test]
    fn parse_skips_blank_and_comments() {
        let roots = parse_tsv("\n// a comment\ndy\tday\n\n");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].input, "dy");
        assert_eq!(roots[0].output, "day");
    }

    #[test]
    fn leading_space_input_preserved() {
        let roots = parse_tsv("\n abc\tAlphabet\n");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].input, " abc");
    }

    #[test]
    fn interior_double_space_is_a_root() {
        let roots = parse_tsv("\n w  a\tWashington\n");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].input, " w  a");
        assert!(roots[0].followups.is_empty());
    }

    #[test]
    fn followup_chain_nests() {
        let roots = parse_tsv("\ndy\tday\ndy 1\tMonday\n");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].followups.len(), 1);
        assert_eq!(roots[0].followups[0].input, "dy 1");
        assert_eq!(roots[0].followups[0].output, "Monday");
    }

    #[test]
    fn absent_parent_makes_root() {
        let roots = parse_tsv("\n.g\tgit\n.g f p\tgit fetch -p\n");
        assert_eq!(roots.len(), 2);
    }

    #[test]
    fn roundtrip_serialize_keeps_all() {
        let src = "\ndy\tday\ndy 1\tMonday\npr\tpre\n";
        let roots = parse_tsv(src);
        let out = serialize_tsv(&roots, &vec![true; roots.len()]);
        let reparsed = parse_tsv(&out);
        assert_eq!(roots, reparsed);
    }

    #[test]
    fn drop_root_drops_its_subtree() {
        let roots = parse_tsv("\ndy\tday\ndy 1\tMonday\npr\tpre\n");
        let out = serialize_tsv(&roots, &[false, true]);
        assert!(!out.contains("day"));
        assert!(!out.contains("Monday"));
        assert!(out.contains("pre"));
    }
}

#[cfg(test)]
mod kbd_tests {
    use super::*;

    #[test]
    fn untouched_roundtrip_is_lossless_modulo_join() {
        let src = "(defsrc a b)\n(deflayer base a b) ;; comment\n(defcfg)";
        let forms = parse_kbd(src);
        let captured = Captured {
            kbd_text: src.to_string(),
            tsv_file_name: "file".to_string(),
            forms: forms.clone(),
            tsv_roots: vec![],
            units: vec![],
            predicate: Predicate::Metamorphic {
                cluster: vec!["a".to_string(), "b".to_string()],
                timing: ClusterTiming {
                    gap: 0,
                    hold: 0,
                    relgap: 0,
                    settle: 0,
                },
                expected: vec![],
            },
        };
        let (kbd, _) = captured.reconstruct_config(&[]);
        let reparsed = parse_kbd(&kbd);
        assert_eq!(reparsed.len(), forms.len());
        for (a, b) in forms.iter().zip(&reparsed) {
            assert_eq!(a.head, b.head);
        }
    }

    #[test]
    fn mutation_collapse_preserves_quoted_atom_and_reparses() {
        // `SExpr` Debug output must keep the quotes of a quoted atom.
        let src = "(deftemplate t (x) (tap-hold 200 200 a b) \"quoted atom\") ;; cmt";
        let forms = parse_kbd(src);
        let inner = collapse_inner_index(match &forms[0].sexprs[3] {
            SExpr::List(l) => l,
            _ => panic!("expected list"),
        })
        .expect("tap-hold collapses");
        assert_eq!(inner, 3);
        let mut sexprs = forms[0].sexprs.clone();
        collapse_elem(&mut sexprs, 3, inner);
        let emitted = debug_form(&sexprs);
        assert!(!emitted.contains("tap-hold"), "collapsed: {emitted}");
        assert!(
            emitted.contains("\"quoted atom\""),
            "quotes survived: {emitted}"
        );
        let reparsed = parse_kbd(&emitted);
        assert_eq!(reparsed.len(), 1);
        let SExpr::Atom(a) = &reparsed[0].sexprs[3] else {
            panic!("collapsed element should be the atom `a`");
        };
        assert_eq!(a.t, "a");
    }

    #[test]
    fn drop_zippy_option_falls_back_to_default() {
        let src = "(defzippy file on-first-press-chord-deadline 20 smart-space full)";
        let forms = parse_kbd(src);
        let mut sexprs = forms[0].sexprs.clone();
        drop_zippy_option(&mut sexprs, "smart-space");
        let emitted = debug_form(&sexprs);
        assert!(emitted.contains("on-first-press-chord-deadline"));
        assert!(!emitted.contains("smart-space"));
        let _lk = cfg_parse_guard();
        let mut fc = FxHashMap::default();
        fc.insert("file".to_string(), "\n n\tno\n".to_string());
        assert!(Kanata::new_from_str(&emitted_full(&emitted), fc).is_ok());
    }

    fn emitted_full(defzippy: &str) -> String {
        format!("(defsrc n)(deflayer base n){defzippy}")
    }

    #[test]
    fn build_units_classifies_builtin() {
        let forms = parse_kbd(BUILTIN_KBD);
        let units = build_units(&forms, 1);
        let mut drop_forms = 0;
        let mut options = 0;
        let mut collapses = 0;
        let mut chords = 0;
        for u in &units {
            match u {
                ConfigUnit::DropForm { .. } => drop_forms += 1,
                ConfigUnit::DropZippyOption { .. } => options += 1,
                ConfigUnit::Collapse { .. } => collapses += 1,
                ConfigUnit::DropChord { .. } => chords += 1,
            }
        }
        assert_eq!(drop_forms, 1, "extra deflayer l2 is droppable");
        assert_eq!(options, 3, "deadline, idle-reactivate, smart-space");
        assert_eq!(collapses, 1, "the tap-hold on spc");
        assert_eq!(chords, 1);
    }
}
