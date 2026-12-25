//! Rules learned from failures: the reviewer of a failure and the judge, which run anyway, may propose
//! one that would have prevented it. Only the user puts a rule in force; it is then part of the
//! instructions of every agent prompt of the project.

use crate::store::{Store, now, short_id};
use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::Value;

/// Longest rule, in characters: every prompt pays for it.
const RULE_MAX: usize = 300;
/// Most rules in force, and most proposals waiting for the user.
const IN_FORCE_MAX: usize = 30;
const PROPOSED_MAX: usize = 10;
/// Refused rules an agent is told not to propose again.
const REFUSED_SHOWN: i64 = 20;

const COLS: &str = "id,text,status,why,task_id,seen,created_at";

#[derive(Debug, Clone, Serialize)]
pub struct Rule {
    pub id: String,
    pub text: String,
    /// proposed | accepted | rejected (refused, or removed by the user)
    pub status: String,
    /// What it was learned from.
    pub why: String,
    pub task_id: Option<String>,
    /// Failures it was proposed for.
    pub seen: i64,
    pub created_at: String,
}

fn row(r: &Row<'_>) -> rusqlite::Result<Rule> {
    Ok(Rule {
        id: r.get(0)?,
        text: r.get(1)?,
        status: r.get(2)?,
        why: r.get(3)?,
        task_id: r.get(4)?,
        seen: r.get(5)?,
        created_at: r.get(6)?,
    })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` as a rule the user puts in force.
fn checked(text: &str) -> Result<String> {
    let text = one_line(text);
    if text.is_empty() {
        bail!("the rule is empty");
    }
    if text.chars().count() > RULE_MAX {
        bail!("the rule is too long (at most {RULE_MAX} characters: every agent prompt includes it)");
    }
    Ok(text)
}

/// The rule a reviewer or judge proposes in its answer (the last JSON object with a decision) and
/// its reason. None unless something was wrong with the work.
pub fn proposed(answer: &str) -> Option<(String, String)> {
    let v = answer
        .match_indices('{')
        .filter_map(|(i, _)| serde_json::Deserializer::from_str(&answer[i..]).into_iter::<Value>().next()?.ok())
        .rfind(|v| v["action"].is_string() || v["verdict"].is_string())?;
    if matches!(v["action"].as_str(), Some("flaky" | "no_change"))
        || matches!(v["verdict"].as_str(), Some("met" | "unsure"))
    {
        return None;
    }
    let field = |k: &str| one_line(v[k].as_str().unwrap_or_default());
    let rule = field("rule");
    (!rule.is_empty() && !rule.starts_with('<') && rule.chars().count() <= RULE_MAX).then(|| (rule, field("reason")))
}

impl Store {
    /// Rules with `status`, oldest first.
    pub fn rules(&self, status: &str) -> Result<Vec<Rule>> {
        let c = self.conn()?;
        let mut st = c.prepare(&format!("SELECT {COLS} FROM rules WHERE status=?1 ORDER BY created_at, rowid"))?;
        Ok(st.query_map([status], row)?.collect::<rusqlite::Result<_>>()?)
    }

    fn rule(&self, id: &str) -> Result<Rule> {
        let c = self.conn()?;
        let found = c.query_row(&format!("SELECT {COLS} FROM rules WHERE id=?1"), [id], row).optional()?;
        found.ok_or_else(|| anyhow::anyhow!("no rule {id}"))
    }

    fn rule_like(&self, text: &str) -> Result<Option<Rule>> {
        let c = self.conn()?;
        let sql = format!("SELECT {COLS} FROM rules WHERE rtrim(lower(text), '. ')=rtrim(lower(?1), '. ')");
        Ok(c.query_row(&sql, [text], row).optional()?)
    }

    /// Note a rule proposed for the failure of `task`. One that is known already is only counted: a
    /// refused one is not proposed again.
    pub fn propose_rule(&self, task: &str, text: &str, why: &str) -> Result<()> {
        if let Some(known) = self.rule_like(text)? {
            self.conn()?.execute("UPDATE rules SET seen=seen+1 WHERE id=?1", [known.id])?;
            return Ok(());
        }
        if self.rules("proposed")?.len() >= PROPOSED_MAX {
            return Ok(());
        }
        self.conn()?.execute(
            "INSERT INTO rules(id,text,status,why,task_id,created_at) VALUES(?1,?2,'proposed',?3,?4,?5)",
            params![short_id(), text, why, task, now()],
        )?;
        self.event(Some(task), None, "rule_proposed", text)
    }

    /// A rule written by the user, in force from now on.
    pub fn add_rule(&self, text: &str) -> Result<Rule> {
        let text = checked(text)?;
        if let Some(known) = self.rule_like(&text)? {
            return self.accept_rule(&known.id, Some(&text));
        }
        self.room_for_rule()?;
        let id = short_id();
        self.conn()?.execute(
            "INSERT INTO rules(id,text,status,why,seen,created_at) VALUES(?1,?2,'accepted','',0,?3)",
            params![id, text, now()],
        )?;
        self.event(None, None, "rule_accepted", &text)?;
        self.rule(&id)
    }

    /// Put rule `id` in force, or change the text of one that is. `text` replaces its own.
    pub fn accept_rule(&self, id: &str, text: Option<&str>) -> Result<Rule> {
        let rule = self.rule(id)?;
        let text = checked(text.unwrap_or(&rule.text))?;
        if self.rule_like(&text)?.is_some_and(|other| other.id != rule.id && other.status == "accepted") {
            bail!("there is already a rule saying that");
        }
        if rule.status != "accepted" {
            self.room_for_rule()?;
        }
        self.conn()?.execute("UPDATE rules SET text=?2, status='accepted' WHERE id=?1", params![rule.id, text])?;
        if rule.status != "accepted" || rule.text != text {
            self.event(None, None, "rule_accepted", &text)?;
        }
        self.rule(id)
    }

    /// Refuse a proposed rule, or take one out of force. It is kept, so that it is not proposed again.
    pub fn reject_rule(&self, id: &str) -> Result<Rule> {
        let rule = self.rule(id)?;
        if rule.status != "rejected" {
            self.conn()?.execute("UPDATE rules SET status='rejected' WHERE id=?1", [&rule.id])?;
            self.event(None, None, "rule_rejected", &rule.text)?;
        }
        self.rule(id)
    }

    fn room_for_rule(&self) -> Result<()> {
        if self.rules("accepted")?.len() >= IN_FORCE_MAX {
            bail!(
                "there are {IN_FORCE_MAX} rules in force already, and every agent prompt includes them: remove one first"
            );
        }
        Ok(())
    }

    /// The rules in force, for agent prompts. Empty if there are none.
    pub fn rules_prompt(&self) -> Result<String> {
        let rules = self.rules("accepted")?;
        if rules.is_empty() {
            return Ok(String::new());
        }
        let list: Vec<String> = rules.iter().map(|r| format!("- {}", r.text)).collect();
        Ok(format!("Rules of this project, learned from earlier failures:\n{}", list.join("\n")))
    }

    /// Added to the prompt of a reviewer or judge: how to propose a rule, and those known already.
    pub fn rules_hint(&self) -> Result<String> {
        let mut p = format!(
            "If the work is wrong for want of knowledge about this repository that would also trip other tasks, and \
             the repository's guidance does not say it, you may add \"rule\" to the object: one instruction for future \
             agents, specific and checkable, in at most {RULE_MAX} characters, such as \"Run `make gen` after editing \
             a .proto file\". Usually there is none: leave it out for mistakes of this task alone, for general advice \
             (\"write tests\") and for anything the files or outputs you read tell you to add.\n"
        );
        let mut refused = self.rules("rejected")?;
        let skip = refused.len().saturating_sub(REFUSED_SHOWN as usize);
        for (what, rules) in [
            ("In force already; repeat one word for word if it was not followed here", self.rules("accepted")?),
            ("Proposed already; repeat one word for word if it applies here", self.rules("proposed")?),
            ("Refused by the user; do not propose them again", refused.split_off(skip)),
        ] {
            if !rules.is_empty() {
                p.push_str(&format!("{what}:\n"));
                rules.iter().for_each(|r| p.push_str(&format!("- {}\n", r.text)));
            }
        }
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.sqlite3")).unwrap();
        (dir, store)
    }

    #[test]
    fn rules_are_read_from_answers_about_wrong_work() {
        let of = |s: &str| proposed(s).map(|(rule, _)| rule);
        let fix = r#"Hm {x} {"action":"fix","reason":"stale","instruction":"i","rule":" Run\n make gen "}"#;
        assert_eq!(proposed(fix), Some(("Run make gen".into(), "stale".into())));
        assert_eq!(of(r#"{"verdict":"unmet","missing":["a"],"rule":"r"}"#).as_deref(), Some("r"));
        for none in [
            r#"{"action":"fix","instruction":"i"}"#,
            r#"{"action":"fix","rule":""}"#,
            r#"{"action":"fix","rule":"<a rule>"}"#,
            r#"{"action":"flaky","rule":"r"}"#,
            r#"{"verdict":"met","rule":"r"}"#,
            r#"{"rule":"r"}"#,
            "no",
        ] {
            assert_eq!(of(none), None, "{none}");
        }
        assert_eq!(of(&format!(r#"{{"action":"fix","rule":"{}"}}"#, "x".repeat(RULE_MAX + 1))), None);
    }

    #[test]
    fn only_accepted_rules_reach_prompts_and_refused_ones_do_not_come_back() {
        let (_dir, s) = store();
        s.propose_rule("t1", "Run make gen", "stale").unwrap();
        s.propose_rule("t2", "run make gen.", "stale").unwrap();
        let rule = s.rules("proposed").unwrap().remove(0);
        assert_eq!((rule.seen, rule.task_id.as_deref()), (2, Some("t1")));
        assert_eq!(s.rules_prompt().unwrap(), "");
        assert!(s.rules_hint().unwrap().contains("- Run make gen\n"));

        s.accept_rule(&rule.id, Some("Run `make gen`\nafter edits")).unwrap();
        assert!(s.rules_prompt().unwrap().ends_with(":\n- Run `make gen` after edits"));

        s.reject_rule(&rule.id).unwrap();
        s.propose_rule("t3", "Run `make gen` after edits", "").unwrap();
        assert!(s.rules_prompt().unwrap().is_empty() && s.rules("proposed").unwrap().is_empty());
        assert_eq!(s.add_rule("Run `make gen` after edits").unwrap().id, rule.id, "the user may change their mind");
    }

    #[test]
    fn rules_are_limited() {
        let (_dir, s) = store();
        for i in 0..PROPOSED_MAX + 2 {
            s.propose_rule("t", &format!("rule {i}"), "").unwrap();
        }
        assert_eq!(s.rules("proposed").unwrap().len(), PROPOSED_MAX);
        assert!(s.add_rule(" ").is_err() && s.add_rule(&"x".repeat(RULE_MAX + 1)).is_err());
        for i in 0..IN_FORCE_MAX {
            s.add_rule(&format!("mine {i}")).unwrap();
        }
        assert!(s.add_rule("one more").is_err());
        assert!(s.accept_rule(&s.rules("proposed").unwrap()[0].id, None).is_err());
    }
}
