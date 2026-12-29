//! Thin wrappers around the `gh` CLI. Shelling out (rather than using an HTTP
//! client) means ralph reuses your existing `gh auth login` and needs no
//! token handling of its own.

use crate::{review, util::run};
use anyhow::Result;
use serde::Deserialize;
use std::{collections::HashSet, path::Path, process::Command};

/// `(name, colour, description)` for each label ralph uses.
pub const LABELS: [(&str, &str, &str); 5] = [
    ("ralph:next", "0e8a16", "Ralph: work on this next"),
    ("ralph:pr", "1d76db", "Ralph: a PR is open for this issue"),
    (
        "ralph:needs-info",
        "fbca04",
        "Ralph: needs more information from a human",
    ),
    (
        "ralph:needs-interactive",
        "d93f0b",
        "Ralph: needs an interactive, human-in-the-loop session",
    ),
    (
        "ralph:skip",
        "c5c5c5",
        "Ralph: not something an agent can do",
    ),
];

/// Extra labels for `ralph --role reviewer`, which go on pull requests. Kept
/// apart from `LABELS` so the author loop doesn't require them.
pub const REVIEW_LABELS: [(&str, &str, &str); 2] = [
    (
        review::CAN_MERGE,
        "0e8a16",
        "Ralph: reviewed, and within the merge rules",
    ),
    (
        review::NEEDS_HUMAN,
        "d93f0b",
        "Ralph: reviewed, and needs a human to look",
    ),
];

pub const NEXT: &str = "ralph:next";

/// Labels meaning "Ralph has already dealt with this; leave it alone".
/// Remove the label to put an issue back in the queue.
pub const PARKED: [&str; 4] = [
    "ralph:pr",
    "ralph:needs-info",
    "ralph:needs-interactive",
    "ralph:skip",
];

/// Project-board Status columns (any case) meaning a human has the issue in
/// hand, so ralph leaves it unless it has `ralph:next`.
pub const BUSY: [&str; 2] = ["In Progress", "In Review"];

#[derive(Clone, Debug)]
pub struct Repo {
    /// "owner/name"
    pub name: String,
    pub default_branch: String,
}

// `Deserialize` derives the JSON -> struct conversion. Fields not listed here
// are ignored, so we only declare what we use.
#[derive(Clone, Debug, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub labels: Vec<Label>,
    /// The issue's project-board cards. Empty when gh can't read them (no
    /// `project` scope), so `default` makes the field optional.
    #[serde(default, rename = "projectItems")]
    pub project_items: Vec<ProjectItem>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProjectItem {
    /// `None` on a board without a Status field, or with no Status set.
    /// gh shapes it like a label (`{"name": ...}`), so `Label` fits.
    pub status: Option<Label>,
}

impl Issue {
    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|l| l.name == name)
    }

    /// Whether the issue's Status, on any board it's on, is one of
    /// `statuses` (ignoring case).
    pub fn has_status(&self, statuses: &[&str]) -> bool {
        self.project_items
            .iter()
            .filter_map(|item| item.status.as_ref())
            .any(|s| {
                statuses
                    .iter()
                    .any(|want| want.eq_ignore_ascii_case(&s.name))
            })
    }
}

pub fn gh(dir: &Path, args: &[&str]) -> Result<String> {
    run(Command::new("gh").current_dir(dir).args(args))
}

/// The GitHub repository for the git repo at `dir`, if `gh` can find one.
pub fn detect(dir: &Path) -> Result<Repo> {
    // gh's JSON uses camelCase; `rename_all` maps it onto snake_case fields.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct View {
        name_with_owner: String,
        default_branch_ref: BranchRef,
    }
    #[derive(Deserialize)]
    struct BranchRef {
        name: String,
    }

    let json = gh(
        dir,
        &["repo", "view", "--json", "nameWithOwner,defaultBranchRef"],
    )?;
    let view: View = serde_json::from_str(&json)?;
    Ok(Repo {
        name: view.name_with_owner,
        default_branch: view.default_branch_ref.name,
    })
}

/// Which of `wanted` (`LABELS` or `REVIEW_LABELS`) the repo doesn't have yet.
pub fn missing_labels(
    dir: &Path,
    repo: &Repo,
    wanted: &[(&'static str, &str, &str)],
) -> Result<Vec<&'static str>> {
    let json = gh(
        dir,
        &[
            "label", "list", "--repo", &repo.name, "--limit", "1000", "--json", "name",
        ],
    )?;
    let existing: Vec<Label> = serde_json::from_str(&json)?;
    Ok(wanted
        .iter()
        .map(|(name, ..)| *name)
        .filter(|name| !existing.iter().any(|l| l.name == *name))
        .collect())
}

/// Create (or update, thanks to `--force`) every label ralph uses.
pub fn create_labels(dir: &Path, repo: &Repo) -> Result<()> {
    for (name, color, description) in LABELS.into_iter().chain(REVIEW_LABELS) {
        gh(
            dir,
            &[
                "label",
                "create",
                name,
                "--repo",
                &repo.name,
                "--color",
                color,
                "--description",
                description,
                "--force",
            ],
        )?;
    }
    Ok(())
}

pub fn open_issues(dir: &Path, repo: &Repo, milestone: Option<&str>) -> Result<Vec<Issue>> {
    let list = |fields: &str| {
        let mut args = vec![
            "issue", "list", "--repo", &repo.name, "--state", "open", "--limit", "1000", "--json",
            fields,
        ];
        if let Some(m) = milestone {
            args.extend(["--milestone", m]);
        }
        gh(dir, &args)
    };
    // Board columns need the `project` scope. Like the board updates, they're
    // best effort: without them ralph goes by labels alone.
    let json = list("number,title,labels,projectItems").or_else(|_| list("number,title,labels"))?;
    Ok(serde_json::from_str(&json)?)
}

/// The issue Ralph should work on next: skip anything parked, already tried
/// this session, or in a `BUSY` column, then take `ralph:next` issues first
/// and oldest first. `ralph:next` overrides `BUSY`, so an issue ralph itself
/// moved to In Progress (`needs-info`) can still be put back.
///
/// Pure function, no I/O, so it is easy to unit-test (see below).
pub fn pick_next<'a>(issues: &'a [Issue], tried: &HashSet<u64>) -> Option<&'a Issue> {
    issues
        .iter()
        .filter(|i| !tried.contains(&i.number))
        .filter(|i| !PARKED.iter().any(|label| i.has_label(label)))
        .filter(|i| i.has_label(NEXT) || !i.has_status(&BUSY))
        // Tuples compare field by field. `false < true`, so `!has_label`
        // puts the ralph:next issues first; then the lowest number wins.
        .min_by_key(|i| (!i.has_label(NEXT), i.number))
}

pub fn add_label(dir: &Path, repo: &Repo, issue: u64, label: &str) -> Result<()> {
    let n = issue.to_string();
    gh(
        dir,
        &[
            "issue",
            "edit",
            &n,
            "--repo",
            &repo.name,
            "--add-label",
            label,
        ],
    )?;
    Ok(())
}

/// Set the Status field to `status` on every project board the issue is on.
/// Returns the titles of the boards it moved; boards without that Status
/// option are left alone.
pub fn set_board_status(dir: &Path, repo: &Repo, issue: u64, status: &str) -> Result<Vec<String>> {
    const QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
      repository(owner: $owner, name: $name) {
        issue(number: $number) {
          projectItems(first: 20) {
            nodes {
              id
              project {
                id
                title
                field(name: \"Status\") {
                  ... on ProjectV2SingleSelectField { id options { id name } }
                }
              }
            }
          }
        }
      }
    }";

    // GraphQL nests everything, so the structs mirror the query's shape.
    #[derive(Deserialize)]
    struct Response {
        data: Data,
    }
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
    }
    #[derive(Deserialize)]
    struct Repository {
        issue: IssueItems,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct IssueItems {
        project_items: Nodes,
    }
    #[derive(Deserialize)]
    struct Nodes {
        nodes: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        id: String,
        project: Project,
    }
    #[derive(Deserialize)]
    struct Project {
        id: String,
        title: String,
        field: Option<Field>,
    }
    // A Status field that isn't single-select comes back as `{}`; `default`
    // turns that into an empty `Field` instead of a parse error.
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Field {
        id: String,
        options: Vec<Choice>,
    }
    #[derive(Deserialize)]
    struct Choice {
        id: String,
        name: String,
    }

    let (owner, name) = repo.name.split_once('/').unwrap_or_default();
    let json = gh(
        dir,
        &[
            "api",
            "graphql",
            "-f",
            &format!("query={QUERY}"),
            "-f",
            &format!("owner={owner}"),
            "-f",
            &format!("name={name}"),
            "-F",
            &format!("number={issue}"),
        ],
    )?;
    let response: Response = serde_json::from_str(&json)?;

    let mut moved = vec![];
    for item in response.data.repository.issue.project_items.nodes {
        let Some(field) = item.project.field else {
            continue;
        };
        let Some(choice) = field
            .options
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(status))
        else {
            continue;
        };
        gh(
            dir,
            &[
                "project",
                "item-edit",
                "--id",
                &item.id,
                "--project-id",
                &item.project.id,
                "--field-id",
                &field.id,
                "--single-select-option-id",
                &choice.id,
            ],
        )?;
        moved.push(item.project.title);
    }
    Ok(moved)
}

/// URL of the open PR whose head is `branch`, if there is one.
pub fn pr_for_branch(dir: &Path, repo: &Repo, branch: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Pr {
        url: String,
    }
    let json = gh(
        dir,
        &[
            "pr", "list", "--repo", &repo.name, "--head", branch, "--state", "open", "--json",
            "url",
        ],
    )?;
    let prs: Vec<Pr> = serde_json::from_str(&json)?;
    Ok(prs.into_iter().next().map(|pr| pr.url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(number: u64, labels: &[&str]) -> Issue {
        Issue {
            number,
            title: format!("issue {number}"),
            labels: labels
                .iter()
                .map(|l| Label {
                    name: l.to_string(),
                })
                .collect(),
            project_items: vec![],
        }
    }

    fn on_boards(mut issue: Issue, statuses: &[Option<&str>]) -> Issue {
        issue.project_items = statuses
            .iter()
            .map(|s| ProjectItem {
                status: s.map(|name| Label {
                    name: name.to_string(),
                }),
            })
            .collect();
        issue
    }

    #[test]
    fn status_matches_any_board_ignoring_case() {
        assert!(!issue(1, &[]).has_status(&BUSY));
        assert!(!on_boards(issue(1, &[]), &[None, Some("Backlog")]).has_status(&BUSY));

        let busy = on_boards(issue(1, &[]), &[Some("Backlog"), Some("in progress")]);
        assert!(busy.has_status(&BUSY));
        assert!(!busy.has_status(&[]));
    }

    #[test]
    fn busy_issues_are_skipped_unless_next() {
        let issues = [
            on_boards(issue(1, &[]), &[Some("In Progress")]),
            on_boards(issue(2, &[]), &[Some("In review")]),
            on_boards(issue(3, &[]), &[Some("Backlog")]),
        ];
        assert_eq!(pick_next(&issues, &HashSet::new()).unwrap().number, 3);

        let issues = [
            on_boards(issue(1, &["ralph:next"]), &[Some("In Progress")]),
            issue(2, &[]),
        ];
        assert_eq!(pick_next(&issues, &HashSet::new()).unwrap().number, 1);
    }

    #[test]
    fn project_items_parse_from_gh() {
        let json = r#"[{"number":7,"title":"t","labels":[],
            "projectItems":[{"status":{"optionId":"x","name":"In review"},"title":"Board"}]},
            {"number":8,"title":"u","labels":[]}]"#;
        let issues: Vec<Issue> = serde_json::from_str(json).unwrap();
        assert!(issues[0].has_status(&BUSY));
        assert!(issues[1].project_items.is_empty());
    }

    #[test]
    fn next_label_wins_then_oldest() {
        let issues = [issue(5, &[]), issue(3, &[]), issue(9, &["ralph:next"])];
        assert_eq!(pick_next(&issues, &HashSet::new()).unwrap().number, 9);

        let issues = [issue(5, &[]), issue(3, &["bug"])];
        assert_eq!(pick_next(&issues, &HashSet::new()).unwrap().number, 3);
    }

    #[test]
    fn parked_and_tried_are_skipped() {
        let issues = [
            issue(1, &["ralph:pr"]),
            issue(2, &["ralph:needs-info", "ralph:next"]),
            issue(3, &[]),
            issue(4, &[]),
        ];
        let tried = HashSet::from([3]);
        assert_eq!(pick_next(&issues, &tried).unwrap().number, 4);

        let tried = HashSet::from([3, 4]);
        assert!(pick_next(&issues, &tried).is_none());
    }
}
