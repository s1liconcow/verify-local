//! Controller-owned predicates over the finite stream of JSONL observations.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use verify_protocol::{validate_id, Check, Response};

const MAX_RULES: usize = 64;
const MAX_KEYS: usize = 16_384;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    event: String,
    rules: BTreeMap<String, Rule>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Rule {
    Never {
        event: String,
    },
    Eventually {
        event: String,
    },
    AtMostOnce {
        event: String,
        #[serde(default)]
        by: Vec<String>,
    },
    Consistent {
        event: String,
        #[serde(default)]
        by: Vec<String>,
        value: String,
    },
    Response {
        when: String,
        then: String,
        #[serde(default)]
        by: Vec<String>,
        within_steps: Option<usize>,
    },
}

fn pointer(path: &str) -> Result<()> {
    validate_id(path, "observation pointer")?;
    if !path.starts_with('/')
        || path
            .split('~')
            .skip(1)
            .any(|part| !part.starts_with(['0', '1']))
    {
        return Err(Error::harness(format!("invalid JSON pointer {path}")));
    }
    Ok(())
}

impl Spec {
    pub fn validate(&self) -> Result<()> {
        pointer(&self.event)?;
        if self.rules.is_empty() || self.rules.len() > MAX_RULES {
            return Err(Error::harness("monitors require 1..=64 rules"));
        }
        for (id, rule) in &self.rules {
            validate_id(id, "monitor property")?;
            let keys = match rule {
                Rule::Never { event } | Rule::Eventually { event } => {
                    validate_id(event, "monitor event")?;
                    continue;
                }
                Rule::AtMostOnce { event, by } | Rule::Consistent { event, by, .. } => {
                    validate_id(event, "monitor event")?;
                    if let Rule::Consistent { value, .. } = rule {
                        pointer(value)?;
                    }
                    by
                }
                Rule::Response {
                    when,
                    then,
                    by,
                    within_steps,
                } => {
                    validate_id(when, "trigger event")?;
                    validate_id(then, "response event")?;
                    if within_steps.is_some_and(|n| !(1..=100_000).contains(&n)) {
                        return Err(Error::harness("within_steps must be in 1..=100000"));
                    }
                    by
                }
            };
            if keys.len() > 8 || keys.iter().collect::<BTreeSet<_>>().len() != keys.len() {
                return Err(Error::harness("by accepts up to eight distinct pointers"));
            }
            for path in keys {
                pointer(path)?;
            }
        }
        Ok(())
    }
}

// Typed scalar tuples keep e.g. 1 and "1" distinct. Bound memory even if a
// single adapter observation fans out to many independent rules.
fn scalar<'a>(obs: &'a Value, path: &str, step: usize) -> Result<&'a Value> {
    let v = obs.pointer(path).unwrap_or(&Value::Null);
    if v.is_boolean() || v.is_i64() || v.is_u64() || v.as_str().is_some_and(|s| s.len() <= 256) {
        Ok(v)
    } else {
        Err(Error::harness(format!(
            "event {step} requires a string (<=256 bytes), integer or boolean at {path}"
        )))
    }
}

fn key(obs: &Value, paths: &[String], step: usize) -> Result<String> {
    let fields = paths
        .iter()
        .map(|p| scalar(obs, p, step))
        .collect::<Result<Vec<_>>>()?;
    let key = serde_json::to_string(&fields)?;
    if key.len() > 1024 {
        return Err(Error::inconclusive("monitor key exceeds 1024 bytes"));
    }
    Ok(key)
}

#[derive(Default)]
struct State {
    seen: bool,
    first: BTreeMap<String, (usize, Value)>,
    // Index outstanding responses in trigger order. A repeated trigger for
    // the same key shares the earliest deadline and cannot postpone it.
    pending: BTreeMap<usize, String>,
}

#[derive(Default)]
pub struct Runner<'a> {
    spec: Option<&'a Spec>,
    states: Vec<State>,
    keys: usize,
}

impl<'a> Runner<'a> {
    pub fn new(spec: Option<&'a Spec>) -> Self {
        let mut runner = Self {
            spec,
            ..Self::default()
        };
        if let Some(spec) = spec {
            runner.states.resize_with(spec.rules.len(), State::default);
        }
        runner
    }

    pub fn observe(&mut self, response: &Response) -> Result<Vec<Check>> {
        let Some(spec) = self.spec else {
            return Ok(Vec::new());
        };
        if let Some(c) = response
            .checks
            .iter()
            .find(|c| spec.rules.contains_key(&c.id))
        {
            return Err(Error::harness(format!("adapter used monitor ID {}", c.id)));
        }
        let step = response.request_id as usize;
        let obs = response.observation.as_ref().unwrap_or(&Value::Null);
        let event = obs
            .pointer(&spec.event)
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::harness(format!(
                    "event {step} requires a string at observation{}",
                    spec.event
                ))
            })?;
        validate_id(event, "observation event")?;
        let mut checks = Vec::new();
        for ((id, rule), state) in spec.rules.iter().zip(&mut self.states) {
            let before = state.first.len();
            if let Some(check) = state.observe(id, rule, obs, event, step, response.terminal)? {
                checks.push(check);
            }
            self.keys = self.keys - before + state.first.len();
            if self.keys > MAX_KEYS {
                return Err(Error::inconclusive("monitor key budget exhausted"));
            }
        }
        Ok(checks)
    }

    /// Oldest open trigger per property, including implicit eventualities at reset.
    pub fn pending(&self) -> BTreeMap<String, usize> {
        let mut open = BTreeMap::new();
        if let Some(spec) = self.spec {
            for ((id, rule), state) in spec.rules.iter().zip(&self.states) {
                if matches!(rule, Rule::Eventually { .. }) && !state.seen {
                    open.insert(id.clone(), 0);
                } else if let Some((&step, _)) = state.pending.first_key_value() {
                    open.insert(id.clone(), step);
                }
            }
        }
        open
    }
}

impl State {
    fn observe(
        &mut self,
        id: &str,
        rule: &Rule,
        obs: &Value,
        event: &str,
        step: usize,
        terminal: bool,
    ) -> Result<Option<Check>> {
        let pass = || Check::new(id, true);
        let fail = |signature: &str| Check::new(id, false).signature(signature);
        match rule {
            Rule::Never { event: forbidden } => Ok(Some(if event == forbidden {
                fail("forbidden_event")
            } else {
                pass()
            })),
            Rule::Eventually { event: target } => {
                if self.seen {
                    return Ok(None);
                }
                self.seen = event == target;
                Ok(if self.seen {
                    Some(pass())
                } else if terminal {
                    Some(fail("missing_at_terminal"))
                } else {
                    None
                })
            }
            Rule::AtMostOnce { event: target, by }
            | Rule::Consistent {
                event: target, by, ..
            } => {
                if event != target {
                    return Ok(None);
                }
                let k = key(obs, by, step)?;
                let value = match rule {
                    Rule::Consistent { value, .. } => scalar(obs, value, step)?.clone(),
                    _ => Value::Null,
                };
                let mut check = pass();
                let first = if let Some((first, previous)) = self.first.get(&k) {
                    if matches!(rule, Rule::AtMostOnce { .. }) {
                        check = fail("duplicate_event");
                    } else if value != *previous {
                        let conflict = json!({
                            "first":first, "key":k, "expected":previous, "actual":value
                        });
                        return Ok(Some(fail("conflicting_value").details(conflict)));
                    }
                    *first
                } else {
                    self.first.insert(k.clone(), (step, value));
                    step
                };
                Ok(Some(check.details(json!({"first":first, "key":k}))))
            }
            Rule::Response {
                when,
                then,
                by,
                within_steps,
            } => {
                let mut resolved = None;
                if event == then || event == when {
                    let k = key(obs, by, step)?;
                    // Resolve first. A trigger needs a strictly later response,
                    // even when both event names are the same.
                    let answer = if event == then {
                        self.first.remove(&k)
                    } else {
                        None
                    };
                    if let Some((trigger, _)) = answer {
                        self.pending.remove(&trigger);
                        resolved = Some(pass().details(json!({"trigger":trigger, "key":k})));
                    }
                    if event == when && !self.first.contains_key(&k) {
                        self.first.insert(k.clone(), (step, Value::Null));
                        self.pending.insert(step, k);
                    }
                }
                if let Some((&trigger, k)) = self.pending.first_key_value() {
                    let expired = within_steps.is_some_and(|n| step - trigger >= n);
                    if expired || terminal {
                        let reason = if expired {
                            "response_deadline"
                        } else {
                            "unanswered_at_terminal"
                        };
                        return Ok(Some(fail(reason).details(json!({
                            "trigger":trigger, "key":k, "expected":then
                        }))));
                    }
                }
                Ok(resolved)
            }
        }
    }
}

/// Parallel to the raw responses. Keep the adapter bytes logically separate
/// so controller evaluations can be independently reconstructed on load.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub spec: Spec,
    pub checks: Vec<Vec<Check>>,
    pub pending: BTreeMap<String, usize>,
}

impl Report {
    pub fn new(spec: &Spec) -> Self {
        Self {
            spec: spec.clone(),
            checks: Vec::new(),
            pending: BTreeMap::new(),
        }
    }

    // A response may arrive earlier in a repaired build. Preserve every
    // trigger and its key, including retries that shared a single answer.
    pub fn missing_at(
        &self,
        step: usize,
        before: &Response,
        after: &Response,
    ) -> Result<Vec<&str>> {
        let mut missing = Vec::new();
        let before = before.observation.as_ref().unwrap_or(&Value::Null);
        let after = after.observation.as_ref().unwrap_or(&Value::Null);
        let old_event = before.pointer(&self.spec.event).and_then(Value::as_str);
        let new_event = after.pointer(&self.spec.event).and_then(Value::as_str);
        for (id, rule) in &self.spec.rules {
            let (event, by) = match rule {
                Rule::Response { when, by, .. } => (when, by),
                Rule::Consistent { event, by, .. } => (event, by),
                Rule::AtMostOnce { event, by } => {
                    // The duplicate itself may disappear after the fix.
                    let first = self.checks[step]
                        .iter()
                        .find(|c| c.id == *id)
                        .and_then(|c| c.details.as_ref())
                        .and_then(|d| d["first"].as_u64());
                    if first != Some(step as u64) {
                        continue;
                    }
                    (event, by)
                }
                // These observe the entire trace unconditionally.
                Rule::Never { .. } | Rule::Eventually { .. } => continue,
            };
            if old_event == Some(event.as_str())
                && (old_event != new_event || key(before, by, step)? != key(after, by, step)?)
            {
                missing.push(id.as_str());
            }
        }
        Ok(missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(rules: Value) -> Spec {
        let config = json!({"event":"/event","rules":rules});
        let spec: Spec = serde_json::from_value(config).unwrap();
        spec.validate().unwrap();
        spec
    }

    fn event(step: u64, name: &str, key: Value) -> Response {
        let mut r = Response::new(step, "state");
        r.observation = Some(json!({"event":name,"id":key}));
        r
    }

    #[test]
    fn overlapping_requests_keep_the_oldest_deadline_and_allow_the_last_step() {
        let rules = spec(json!({
            "ack":{"kind":"response","when":"send","then":"ack","by":["/id"],"within_steps":3}
        }));
        let mut runner = Runner::new(Some(&rules));
        for (i, id) in [json!(1), json!("1"), json!(1)].into_iter().enumerate() {
            let sent = event(i as u64, "send", id);
            assert!(runner.observe(&sent).unwrap().is_empty());
        }
        assert_eq!(runner.pending()["ack"], 0);
        let ok = runner.observe(&event(3, "ack", json!(1))).unwrap();
        assert!(ok[0].ok);
        assert_eq!(runner.pending()["ack"], 1);
        let bad = runner.observe(&event(4, "ack", json!(1))).unwrap();
        assert_eq!(bad[0].signature.as_deref(), Some("response_deadline"));
        assert_eq!(bad[0].details.as_ref().unwrap()["trigger"], 1);
    }

    #[test]
    fn streaming_responses_agree_with_a_history_scan_for_all_five_event_schedules() {
        // Two IDs, sends and acknowledgements, and an unrelated event.
        let (send, ack) = ("send", "ack");
        let alphabet = [(send, 0), (send, 1), (ack, 0), (ack, 1), ("idle", 0)];
        for deadline in [None, Some(2usize)] {
            let rules = spec(json!({
                "reply":{"kind":"response","when":"send","then":"ack","by":["/id"],
                         "within_steps":deadline}
            }));
            for mut code in 0..alphabet.len().pow(5) {
                let mut history = Vec::new();
                let mut runner = Runner::new(Some(&rules));
                for step in 0..5 {
                    let (name, id) = alphabet[code % alphabet.len()];
                    code /= alphabet.len();
                    history.push((name, id));
                    let mut r = event(step as u64, name, json!(id));
                    r.terminal = step == 4;
                    let checks = runner.observe(&r).unwrap();

                    // Independent definition: each send needs a matching ack
                    // somewhere in its strict suffix, up to the current event.
                    let open = (0..=step).find(|&i| {
                        let (kind, key) = history[i];
                        kind == "send" && !history[i + 1..].contains(&("ack", key))
                    });
                    let oldest = runner.pending().get("reply").copied();
                    assert_eq!(oldest, open, "{history:?}");
                    let due = match (open, deadline) {
                        (Some(i), Some(n)) => r.terminal || step - i >= n,
                        (Some(_), None) => r.terminal,
                        (None, _) => false,
                    };
                    let failed = checks.iter().any(|c| !c.ok);
                    assert_eq!(failed, due, "{history:?} with deadline {deadline:?}");
                    if failed {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn an_event_cannot_answer_its_own_trigger() {
        let rules = spec(json!({
            "tick":{"kind":"response","when":"tick","then":"tick"}
        }));
        let mut runner = Runner::new(Some(&rules));
        let initial = runner.observe(&event(0, "tick", json!(0))).unwrap();
        assert!(initial.is_empty());
        let mut last = event(1, "tick", json!(0));
        last.terminal = true;
        let checks = runner.observe(&last).unwrap();
        assert_eq!(
            checks[0].signature.as_deref(),
            Some("unanswered_at_terminal")
        );
        assert_eq!(checks[0].details.as_ref().unwrap()["trigger"], 1);
    }

    #[test]
    fn independent_rules_see_reset_and_terminal_and_do_not_invent_coverage() {
        let rules = spec(json!({
            "once":{"kind":"at_most_once","event":"put","by":["/id"]},
            "safe":{"kind":"never","event":"put"},
            "seen":{"kind":"eventually","event":"get"},
            "quiet":{"kind":"response","when":"absent","then":"get"}
        }));
        let mut runner = Runner::new(Some(&rules));
        let first = runner.observe(&event(0, "put", json!("x"))).unwrap();
        assert_eq!(first.len(), 2);
        assert!(first[0].ok);
        assert_eq!(first[1].signature.as_deref(), Some("forbidden_event"));
        let mut last = event(1, "put", json!("x"));
        last.terminal = true;
        let checks = runner.observe(&last).unwrap();
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].signature.as_deref(), Some("duplicate_event"));
        assert_eq!(checks[2].signature.as_deref(), Some("missing_at_terminal"));
    }

    #[test]
    fn vote_consistency_is_scoped_to_voter_and_term() {
        let rules = spec(json!({
            "vote":{"kind":"consistent","event":"vote","by":["/node","/term"],"value":"/candidate"}
        }));
        let mut runner = Runner::new(Some(&rules));
        let mut ballot = |step, node: &str, term: u64, candidate: &str| {
            let mut response = Response::new(step, "state");
            response.observation = Some(json!({
                "event":"vote", "node":node, "term":term, "candidate":candidate
            }));
            runner.observe(&response).unwrap().remove(0)
        };
        assert!(ballot(0, "x", 1, "a").ok);
        assert!(ballot(1, "x", 1, "a").ok);
        assert!(ballot(2, "x", 2, "b").ok);
        assert!(ballot(3, "y", 1, "b").ok);
        let bad = ballot(4, "x", 1, "b");
        assert_eq!(bad.signature.as_deref(), Some("conflicting_value"));
        let details = bad.details.unwrap();
        assert_eq!(details["first"], 0);
        assert_eq!(details["expected"], "a");
        assert_eq!(details["actual"], "b");
    }

    #[test]
    fn malformed_inputs_and_adapter_collisions_fail_closed() {
        let rules = spec(json!({
            "once":{"kind":"at_most_once","event":"put","by":["/id"]}
        }));
        let mut runner = Runner::new(Some(&rules));
        for v in [Value::Null, json!(1.5), json!({}), json!([])] {
            assert!(runner.observe(&event(0, "put", v)).is_err());
        }
        let mut response = event(0, "wait", json!("id"));
        response.checks.push(Check::new("once", true));
        assert!(runner.observe(&response).is_err());
        assert!(runner.observe(&Response::new(0, "state")).is_err());
        for bad in ["name", "/~9", "/~"] {
            assert!(pointer(bad).is_err());
        }
        assert!(pointer("/a~0b/c~1d").is_ok());
    }

    #[test]
    fn exhausting_the_key_budget_is_inconclusive() {
        let rules = spec(json!({
            "once":{"kind":"at_most_once","event":"put","by":["/id"]}
        }));
        let mut runner = Runner::new(Some(&rules));
        for i in 0..MAX_KEYS {
            runner.observe(&event(i as u64, "put", json!(i))).unwrap();
        }
        assert!(matches!(
            runner.observe(&event(MAX_KEYS as u64, "put", json!(MAX_KEYS))),
            Err(Error::Inconclusive(_))
        ));
    }
}
