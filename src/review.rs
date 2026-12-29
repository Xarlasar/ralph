//! Reviewer role (`ralph --role reviewer`): which pull request to review next,
//! what earlier reviews said, and whether ralph may merge one.
//!
//! Like the author role, nothing is remembered on disk. Each review ends with
//! a comment on the PR, and a hidden line in that comment ([`Record`]) is what
//! later runs read. A record names the exact change it reviewed (its *patch
//! id*, see [`patch_id`]), so any new commit makes the PR due for review again.
//!
//! The agent only reports what it found. Whether a PR may be merged is decided
//! here, by code, from the repo's `.ralph.json` ([`Rules`]).

use crate::{
    github::{Label, Repo, gh},
    prompt::{Outcome, Risk},
    util,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

/// Labels that sort reviewed PRs for the human. ralph itself goes by the
/// records, so changing a label by hand doesn't affect it.
pub const CAN_MERGE: &str = "ralph:can-merge";
pub const NEEDS_HUMAN: &str = "ralph:needs-human";

/// How often reviewers may fix a PR before the next one can only report.
/// Without a limit, two agents that disagree would go back and forth forever.
pub const MAX_FIXES: usize = 2;

/// The merge rules, read from the default branch so a PR can't relax them.
pub const RULES_FILE: &str = ".ralph.json";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pr {
    pub number: u64,
    pub title: String,
    #[serde(rename = "headRefName")]
    pub branch: String,
    #[serde(rename = "baseRefName")]
    pub base: String,
    pub is_draft: bool,
    pub is_cross_repository: bool,
    /// "MERGEABLE", "CONFLICTING", or "UNKNOWN" while GitHub works it out.
    pub mergeable: String,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default, rename = "statusCheckRollup")]
    pub checks: Vec<Check>,
}

/// One CI result. GitHub mixes two kinds in one list: check runs (`status` +
/// `conclusion`) and the older commit statuses (`state`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Check {
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub state: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ci {
    /// Still running, or nothing reported yet (as right after a push).
    Pending,
    Passed,
    Failed,
}

impl Pr {
    /// The author loop's own PRs: from `ralph/issue-<n>` in this repo, into
    /// the default branch, and not drafts.
    pub fn is_ours(&self, default_branch: &str) -> bool {
        self.issue().is_some()
            && self.base == default_branch
            && !self.is_draft
            && !self.is_cross_repository
    }

    /// The issue the PR is for, from its branch name.
    pub fn issue(&self) -> Option<u64> {
        self.branch.strip_prefix("ralph/issue-")?.parse().ok()
    }

    pub fn conflicts(&self) -> bool {
        self.mergeable == "CONFLICTING"
    }

    pub fn ci(&self) -> Ci {
        let results: Vec<Ci> = self.checks.iter().map(Check::result).collect();
        if results.contains(&Ci::Failed) {
            Ci::Failed
        } else if results.is_empty() || results.contains(&Ci::Pending) {
            Ci::Pending
        } else {
            Ci::Passed
        }
    }
}

impl Check {
    fn result(&self) -> Ci {
        // Whichever of the two fields this kind of check fills in last.
        let done = self.conclusion.as_deref().filter(|c| !c.is_empty());
        match done.or(self.state.as_deref()) {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => Ci::Passed,
            None | Some("PENDING" | "EXPECTED") => Ci::Pending,
            // FAILURE, ERROR, CANCELLED, TIMED_OUT, ACTION_REQUIRED, ...
            Some(_) => Ci::Failed,
        }
    }
}

/// What one review concluded, stored in its PR comment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Which version of the change this is about (after any fixes).
    pub patch: String,
    pub outcome: Outcome,
    pub risk: Risk,
}

const RECORD_START: &str = "<!-- ralph-review ";
const RECORD_END: &str = " -->";

impl Record {
    /// A comment body: text for the human, then the record itself, which
    /// GitHub doesn't show because it's an HTML comment.
    pub fn comment(&self, text: &str) -> Result<String> {
        let json = serde_json::to_string(self)?;
        Ok(format!(
            "**Ralph (automated):** {text}\n\n{RECORD_START}{json}{RECORD_END}"
        ))
    }

    fn parse(body: &str) -> Option<Record> {
        // Last line only, so text quoted higher up can't pass for a record.
        let line = body.trim_end().lines().last()?;
        let json = line.strip_prefix(RECORD_START)?.strip_suffix(RECORD_END)?;
        serde_json::from_str(json).ok()
    }
}

/// What a PR is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A review; `may_fix` is false once `MAX_FIXES` is used up.
    Review { may_fix: bool },
    /// Reviewed and clean: up to the merge rules.
    Clean(Risk),
    /// The human's turn, until the change itself changes.
    Human,
}

/// Pure function, like `github::pick_next`: from a PR's records (oldest first)
/// and its current patch id, work out what it's waiting for.
pub fn next_step(records: &[Record], patch: &str, conflicts: bool) -> Step {
    let settled = |r: &Record| r.outcome != Outcome::Fixed;
    if let Some(last) = records.last()
        && last.patch == patch
        && settled(last)
    {
        match last.outcome {
            // A conflict needs work even though the change was fine.
            Outcome::Clean if !conflicts => return Step::Clean(last.risk),
            Outcome::Clean => {}
            _ => return Step::Human,
        }
    }
    // Count the fixes since a review last settled: new commits from a human
    // start over.
    let fixes = records.iter().rev().take_while(|r| !settled(r)).count();
    Step::Review {
        may_fix: fixes < MAX_FIXES,
    }
}

/// `.ralph.json`, for example:
///
/// ```json
/// { "merge": { "max_lines": 150, "protected": ["**/migrations/**"] } }
/// ```
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    merge: Rules,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)] // A typo shouldn't silently drop a rule.
pub struct Rules {
    /// Most changed lines (added + removed) ralph may merge by itself.
    pub max_lines: u64,
    /// Git glob patterns, from the repo root. A PR touching any needs a human.
    pub protected: Vec<String>,
}

/// The size of a change, and which protected files it touches.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub lines: u64,
    pub binary: bool,
    pub protected: Vec<String>,
}

/// Why ralph may not merge a clean PR. Empty means it may, once CI passes.
pub fn blockers(risk: Risk, size: &Size, rules: Option<&Rules>) -> Vec<String> {
    let Some(rules) = rules else {
        return vec![format!("the default branch has no {RULES_FILE}")];
    };
    let mut why = vec![];
    if risk != Risk::Low {
        why.push("the reviewer rated it high risk".into());
    }
    if size.lines > rules.max_lines {
        why.push(format!(
            "{} changed lines (limit {})",
            size.lines, rules.max_lines
        ));
    }
    if size.binary {
        why.push("it changes a binary file".into());
    }
    if let Some(first) = size.protected.first() {
        why.push(match size.protected.len() {
            1 => format!("it touches `{first}`"),
            n => format!("it touches `{first}` and {} more protected files", n - 1),
        });
    }
    why
}

// ---- git: everything about the change itself -------------------------------

fn tracking(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

fn diff_range(base: &str, branch: &str) -> String {
    // Three dots: what `branch` changed since it split from `base`.
    format!("{}...{}", tracking(base), tracking(branch))
}

/// Update our copies of the remote's branches.
pub fn fetch(root: &Path) -> Result<()> {
    util::git(
        root,
        &[
            "fetch",
            "--quiet",
            "--prune",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    )?;
    Ok(())
}

/// A hash of the change a branch makes. Unlike a commit id it survives merging
/// the default branch in, as long as the change itself stays the same.
pub fn patch_id(root: &Path, base: &str, branch: &str) -> Result<String> {
    let diff = Command::new("git")
        .arg("-C")
        .arg(root)
        // Ignore the user's diff settings, which would change the hash.
        .args(["diff", "--no-ext-diff", "--no-textconv", "--no-color"])
        .args(["--full-index", "--binary", &diff_range(base, branch)])
        .output()?;
    if !diff.status.success() {
        bail!("git diff failed for {branch}");
    }
    let mut child = Command::new("git")
        // Not --stable: that ignores whitespace, which matters in Python.
        .args(["patch-id", "--verbatim"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take() // dropped after this statement, which closes the pipe
        .context("no stdin pipe")?
        .write_all(&diff.stdout)?;
    let out = child.wait_with_output()?;
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    // "<patch id> <commit id>"; empty for an empty diff.
    Ok(out.split_whitespace().next().unwrap_or("empty").to_string())
}

pub fn head(root: &Path, branch: &str) -> Result<String> {
    util::git(root, &["rev-parse", &tracking(branch)])
}

/// Whether the default branch has commits this one lacks, so its CI run didn't
/// test what a merge would produce.
pub fn is_behind(root: &Path, base: &str, branch: &str) -> Result<bool> {
    let range = format!("{}..{}", tracking(branch), tracking(base));
    Ok(util::git(root, &["rev-list", "--count", &range])? != "0")
}

pub fn rules(root: &Path, base: &str) -> Result<Option<Rules>> {
    let file = format!("{}:{RULES_FILE}", tracking(base));
    if util::git(root, &["cat-file", "-e", &file]).is_err() {
        return Ok(None);
    }
    let json = util::git(root, &["show", &file])?;
    let parsed: RulesFile = serde_json::from_str(&json)
        .with_context(|| format!("{RULES_FILE} on {base} is not valid"))?;
    Ok(Some(parsed.merge))
}

pub fn size(root: &Path, base: &str, branch: &str, rules: &Rules) -> Result<Size> {
    let range = diff_range(base, branch);
    // --no-renames lists a moved file under both names, so moving a protected
    // file away counts as touching it.
    let numstat = util::git(root, &["diff", "--no-renames", "--numstat", &range])?;
    let mut size = Size::default();
    for line in numstat.lines() {
        for count in line.split('\t').take(2) {
            match count.parse::<u64>() {
                Ok(n) => size.lines += n,
                Err(_) => size.binary = true, // git prints "-"
            }
        }
    }

    // Let git match the patterns: `:(top,glob)` is its own `**` syntax.
    let patterns = rules
        .protected
        .iter()
        .map(String::as_str)
        .chain([RULES_FILE]) // The rules always protect themselves.
        .map(|p| format!(":(top,glob){p}"))
        .collect::<Vec<_>>();
    let mut args = vec!["diff", "--no-renames", "--name-only", &range, "--"];
    args.extend(patterns.iter().map(String::as_str));
    size.protected = util::git(root, &args)?
        .lines()
        .map(str::to_string)
        .collect();
    Ok(size)
}

// ---- gh: pull requests, comments, merging ----------------------------------

pub fn open_prs(dir: &Path, repo: &Repo) -> Result<Vec<Pr>> {
    let json = gh(
        dir,
        &[
            "pr",
            "list",
            "--repo",
            &repo.name,
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,title,headRefName,baseRefName,isDraft,isCrossRepository,mergeable,labels,statusCheckRollup",
        ],
    )?;
    let mut prs: Vec<Pr> = serde_json::from_str(&json)?;
    prs.retain(|pr| pr.is_ours(&repo.default_branch));
    prs.sort_by_key(|pr| pr.number);
    Ok(prs)
}

/// The account ralph comments as. Records by anyone else don't count.
pub fn viewer(dir: &Path) -> Result<String> {
    gh(dir, &["api", "user", "--jq", ".login"])
}

pub fn records(dir: &Path, repo: &Repo, pr: u64, viewer: &str) -> Result<Vec<Record>> {
    #[derive(Deserialize)]
    struct Comment {
        user: Option<User>,
        body: Option<String>,
    }
    #[derive(Deserialize)]
    struct User {
        login: String,
    }
    let path = format!("repos/{}/issues/{pr}/comments?per_page=100", repo.name);
    // --slurp wraps the pages in one array, so this parses as a list of lists.
    let json = gh(dir, &["api", "--paginate", "--slurp", &path])?;
    let pages: Vec<Vec<Comment>> = serde_json::from_str(&json)?;
    Ok(pages
        .into_iter()
        .flatten()
        .filter(|c| c.user.as_ref().is_some_and(|u| u.login == viewer))
        .filter_map(|c| Record::parse(&c.body?))
        .collect())
}

pub fn comment(dir: &Path, repo: &Repo, pr: u64, body: &str) -> Result<()> {
    let n = pr.to_string();
    gh(
        dir,
        &["pr", "comment", &n, "--repo", &repo.name, "--body", body],
    )?;
    Ok(())
}

/// Give the PR `label` and take away the other review label. `None` removes
/// both.
pub fn set_label(dir: &Path, repo: &Repo, pr: &Pr, label: Option<&str>) -> Result<()> {
    let path = format!("repos/{}/issues/{}/labels", repo.name, pr.number);
    for old in [CAN_MERGE, NEEDS_HUMAN] {
        if label != Some(old) && pr.labels.iter().any(|l| l.name == old) {
            gh(dir, &["api", "-X", "DELETE", &format!("{path}/{old}")])?;
        }
    }
    if let Some(label) = label {
        gh(dir, &["api", &path, "-f", &format!("labels[]={label}")])?;
    }
    Ok(())
}

/// Merge the default branch into the PR's branch, on GitHub.
pub fn update_branch(dir: &Path, repo: &Repo, pr: u64) -> Result<()> {
    let n = pr.to_string();
    gh(dir, &["pr", "update-branch", &n, "--repo", &repo.name])?;
    Ok(())
}

/// Merge the PR, unless someone pushed to it since we looked (`head`).
pub fn merge(dir: &Path, repo: &Repo, pr: u64, head: &str) -> Result<()> {
    let n = pr.to_string();
    gh(
        dir,
        &[
            "pr",
            "merge",
            &n,
            "--repo",
            &repo.name,
            "--merge",
            "--match-head-commit",
            head,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn record(patch: &str, outcome: Outcome) -> Record {
        Record {
            patch: patch.into(),
            outcome,
            risk: Risk::Low,
        }
    }

    #[test]
    fn records_survive_a_comment_and_reject_quotes() {
        let r = record("abc", Outcome::NeedsHuman);
        let body = r.comment("looks odd").unwrap();
        assert_eq!(Record::parse(&body), Some(r));
        assert_eq!(Record::parse(&format!("{body}\n\nwhat is this?")), None);
        assert_eq!(Record::parse("no record"), None);
    }

    #[test]
    fn steps() {
        use Outcome::{Clean, Fixed, NeedsHuman};
        let fix = Step::Review { may_fix: true };
        let look = Step::Review { may_fix: false };

        assert_eq!(next_step(&[], "a", false), fix);
        let clean = [record("a", Clean)];
        assert_eq!(next_step(&clean, "a", false), Step::Clean(Risk::Low));
        assert_eq!(next_step(&clean, "b", false), fix, "new commits");
        assert_eq!(next_step(&clean, "a", true), fix, "conflict");
        let human = [record("a", NeedsHuman)];
        assert_eq!(next_step(&human, "a", true), Step::Human);

        // A fix always gets a fresh look, and the third look can't fix.
        let once = [record("b", Fixed)];
        assert_eq!(next_step(&once, "b", false), fix);
        let twice = [record("b", Fixed), record("c", Fixed)];
        assert_eq!(next_step(&twice, "c", false), look);
        // Counting starts over after a settled review.
        let again = [
            record("b", Fixed),
            record("c", Fixed),
            record("c", NeedsHuman),
        ];
        assert_eq!(next_step(&again, "d", false), fix);
    }

    #[test]
    fn blockers_explain_themselves() {
        let rules = Rules {
            max_lines: 100,
            protected: vec![],
        };
        let small = Size {
            lines: 100,
            ..Size::default()
        };
        assert!(blockers(Risk::Low, &small, Some(&rules)).is_empty());
        assert_eq!(blockers(Risk::Low, &small, None).len(), 1);
        let bad = Size {
            lines: 101,
            binary: true,
            protected: vec!["x".into(), "y".into()],
        };
        assert_eq!(blockers(Risk::High, &bad, Some(&rules)).len(), 4);
    }

    #[test]
    fn ci_needs_every_check_to_pass() {
        let pr = |checks: &str| -> Pr {
            serde_json::from_str(&format!(
                r#"{{"number":1,"title":"t","headRefName":"ralph/issue-7","baseRefName":"main",
                "isDraft":false,"isCrossRepository":false,"mergeable":"MERGEABLE",
                "statusCheckRollup":{checks}}}"#
            ))
            .unwrap()
        };
        let ok = r#"{"status":"COMPLETED","conclusion":"SUCCESS"}"#;
        assert_eq!(pr("[]").ci(), Ci::Pending);
        assert_eq!(pr(&format!("[{ok}]")).ci(), Ci::Passed);
        let running = format!(r#"[{ok},{{"status":"IN_PROGRESS","conclusion":""}}]"#);
        assert_eq!(pr(&running).ci(), Ci::Pending);
        let failed = format!(r#"[{ok},{{"state":"FAILURE"}}]"#);
        assert_eq!(pr(&failed).ci(), Ci::Failed);

        assert_eq!(pr("[]").issue(), Some(7));
        assert!(pr("[]").is_ours("main"));
        assert!(!pr("[]").is_ours("trunk"));
    }

    /// Real git: the patch id and the protected paths are what stands between
    /// an unreviewed change and the default branch.
    #[test]
    fn git_facts() {
        let dir = std::env::temp_dir().join(format!("ralph-review-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("app/migrations")).unwrap();
        let git = |args: &[&str]| {
            let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@t"];
            all.extend(args);
            util::git(&dir, &all).unwrap()
        };
        let commit = |file: &str, text: &str| {
            fs::write(dir.join(file), text).unwrap();
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", file]);
        };
        // Stand in for a fetch: point the tracking refs at local branches.
        let track = || {
            for b in ["main", "pr"] {
                git(&["update-ref", &tracking(b), b]);
            }
        };

        git(&["init", "-q", "-b", "main"]);
        commit("app/a.py", "if x:\n    y()\nz()\n");
        assert_eq!(
            rules(&dir, "main").ok().flatten().map(|r| r.max_lines),
            None
        );
        commit(
            RULES_FILE,
            r#"{"merge":{"max_lines":9,"protected":["**/migrations/**"]}}"#,
        );
        git(&["branch", "pr"]);
        commit("other.py", "1\n");
        git(&["switch", "-q", "pr"]);
        commit("app/a.py", "if x:\n    y()\n    z()\n");
        track();

        let rules = rules(&dir, "main").unwrap().unwrap();
        let first = patch_id(&dir, "main", "pr").unwrap();
        assert!(is_behind(&dir, "main", "pr").unwrap());
        assert_eq!(
            size(&dir, "main", "pr", &rules).unwrap(),
            Size {
                lines: 2,
                ..Size::default()
            }
        );

        // Merging main in moves the branch but keeps the reviewed change.
        git(&["merge", "-q", "--no-edit", "main"]);
        track();
        assert!(!is_behind(&dir, "main", "pr").unwrap());
        assert_eq!(patch_id(&dir, "main", "pr").unwrap(), first);

        // Indentation alone is a different change.
        commit("app/a.py", "if x:\n    y()\n  z()\n");
        track();
        assert_ne!(patch_id(&dir, "main", "pr").unwrap(), first);

        commit("app/migrations/0002_x.py", "x\n");
        commit(RULES_FILE, r#"{"merge":{"max_lines":999,"protected":[]}}"#);
        track();
        let touched = size(&dir, "main", "pr", &rules).unwrap().protected;
        assert_eq!(touched, [RULES_FILE, "app/migrations/0002_x.py"]);
        assert_eq!(super::rules(&dir, "main").unwrap().unwrap().max_lines, 9);

        fs::remove_dir_all(&dir).unwrap();
    }
}
