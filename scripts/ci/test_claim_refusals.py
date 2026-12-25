#!/usr/bin/env python3
"""Tests for claim_refusals.py with a small runtime of its own."""
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import claim_refusals  # noqa: E402

STORE = '''
store_methods! {
    async fn claim_next(&self, tx: &mut Transaction) -> Result<()> {
        check(body).map_err(|_| refuse(StatusCode::CONFLICT, "before_the_choice"))?;
        tx.handing_out = Some(HandOut { task_id });
        // refuse(StatusCode::CONFLICT, "only_in_a_comment")
        let text = "a brace } in a text";
        Self::turn(tx).await?;
        super::scopes::open(tx)?;
        Err(refuse(
            axum::http::StatusCode::CONFLICT,
            "directly",
        ))
    }
    async fn turn(tx: &mut Transaction) -> Result<()> { Err(super::refuse(StatusCode::CONFLICT, super::names::GAP)) }
    async fn elsewhere(&self) -> Result<()> { Err(refuse(StatusCode::CONFLICT, "not_on_the_path")) }
}
#[cfg(test)]
mod tests { fn turn() { refuse(StatusCode::CONFLICT, "only_in_a_test"); } }
'''
SCOPES = '''
fn no(reason: &'static str) -> RuntimeError { refuse(StatusCode::CONFLICT, reason) }
pub(super) fn open(tx: &mut Transaction) -> Result<()> { if x { return Err(no("given_to_a_helper")); }
    Err(RuntimeError::Protocol { status, response: json!({"reason": "in_an_answer"}) }) }
'''
FAULTS = '''
const OWN: &[&str] = &["directly", GAP, "given_to_a_helper"];
const OTHERS: &[&str] = &["in_an_answer"];
'''


class ClaimRefusals(unittest.TestCase):
    def problems(self, faults):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            for name, text in {"store": STORE, "scopes": SCOPES, "names": 'pub(super) const GAP: &str = "by_a_constant";', "claim_faults": faults}.items():
                (root / f"{name}.rs").write_text(text)
            return claim_refusals.problems(root, ["claim_next"])

    def test_every_reason_after_the_choice_is_found(self):
        answer, found, _ = self.problems(FAULTS)
        self.assertEqual(sorted(found), ["by_a_constant", "directly", "given_to_a_helper", "in_an_answer"])
        self.assertEqual(answer, [])

    def test_a_reason_on_neither_list_or_on_both_fails(self):
        answer, _, _ = self.problems(FAULTS.replace('"given_to_a_helper"', '"in_an_answer"'))
        self.assertEqual(answer, ["in_an_answer is on both lists.", "given_to_a_helper is on neither list: claim_next > scopes::open"])

    def test_a_refused_completion_is_walked_for_its_422_alone(self):
        source = '''
fn checked(body: Value) -> Result<()> { if a { return Err(refuse(StatusCode::CONFLICT, "a_conflict")); }
    if b { return Err(protocol(StatusCode::UNPROCESSABLE_ENTITY, json!({"reason": "in_an_answer"}))); }
    Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "a_value")) }
'''
        lists = 'const VALUES: &[&str] = &["a_value"];\nconst OTHERS: &[&str] = &[];'
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            (root / "rules.rs").write_text(source)
            (root / "refused_commands.rs").write_text(lists)
            answer, found, _ = claim_refusals.problems(root, ["checked"], ("refused_commands.rs", "VALUES", "OTHERS"), True)
        self.assertEqual(sorted(found), ["a_value", "in_an_answer"])
        self.assertEqual(answer, ["in_an_answer is on neither list: checked"])

    def test_a_422_with_a_given_reason_is_found(self):
        source = '''
fn checked(body: Value) -> Result<()> { targets::validate(body)?; decode(body, "undecodable")?;
    if a { return Err(typed(StatusCode::GONE, "expired")); }
    Err(typed(StatusCode::UNPROCESSABLE_ENTITY, "unsupported")) }
fn typed(status: StatusCode, reason: &'static str) -> RuntimeError { RuntimeError::Refused { status, reason } }
fn decode(body: Value, invalid: &'static str) -> Result<()> { inner(body, invalid) }
fn inner(body: Value, invalid: &'static str) -> Result<()> { Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, invalid)) }
'''
        targets = '''
fn validate(body: Value) -> Result<()> { Err(refuse_target("no_target", false)) }
fn refuse_target(reason: &'static str, retryable: bool) -> RuntimeError {
    RuntimeError::Protocol { status: if retryable { StatusCode::CONFLICT } else { StatusCode::UNPROCESSABLE_ENTITY }, response: json!({"reason": reason}) } }
'''
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            (root / "rules.rs").write_text(source)
            (root / "targets.rs").write_text(targets)
            (root / "refused_commands.rs").write_text('const VALUES: &[&str] = &["undecodable"];\nconst OTHERS: &[&str] = &["no_target"];')
            answer, found, _ = claim_refusals.problems(root, ["checked"], ("refused_commands.rs", "VALUES", "OTHERS"), True)
        self.assertEqual(sorted(found), ["no_target", "undecodable", "unsupported"])
        self.assertEqual(answer, ["unsupported is on neither list: checked"])


if __name__ == "__main__":
    unittest.main()
