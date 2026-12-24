use super::{Connection, FactorSpec, OptionalExtension, Result, Serialize, Store, params};
use qb_schema::Actor;
use std::{collections::HashSet, str::FromStr};

const MAX_TAGS: usize = 32;

pub(super) fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS research_labels (
            kind TEXT NOT NULL CHECK(kind IN ('factor','run')),
            id TEXT NOT NULL,
            tags_json TEXT NOT NULL DEFAULT '[]',
            archived_at TEXT,
            archived_by TEXT,
            updated_at TEXT NOT NULL,
            PRIMARY KEY(kind, id)
        );",
    )?;
    Ok(())
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelKind {
    Factor,
    Run,
}

impl LabelKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Factor => "factor",
            Self::Run => "run",
        }
    }
}

impl FromStr for LabelKind {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "factor" => Ok(Self::Factor),
            "run" => Ok(Self::Run),
            _ => Err("kind must be factor or run"),
        }
    }
}

pub struct LabelTags(Vec<String>);

impl TryFrom<Vec<String>> for LabelTags {
    type Error = &'static str;

    fn try_from(tags: Vec<String>) -> std::result::Result<Self, Self::Error> {
        if tags.len() > MAX_TAGS {
            return Err("at most 32 tags are allowed");
        }
        let valid = tags
            .iter()
            .map(|tag| valid_tag(tag))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Self(normalize_tags(valid)))
    }
}

fn valid_tag(raw: &str) -> std::result::Result<&str, &'static str> {
    let tag = raw.trim();
    if !(1..=32).contains(&tag.chars().count()) {
        return Err("each trimmed tag must contain 1 to 32 characters");
    }
    if raw.contains(|c: char| c.is_control() || c == ',') {
        return Err("tags must not contain control characters or commas");
    }
    Ok(tag)
}

fn normalize_tags<'a>(tags: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    tags.into_iter()
        .filter(|tag| seen.insert(tag.to_lowercase()))
        .take(MAX_TAGS)
        .map(str::to_owned)
        .collect()
}

fn inherited_tags(spec: &str) -> Result<Vec<String>> {
    let spec: FactorSpec = serde_json::from_str(spec)?;
    // Legacy registrations allowed arbitrary tags. Keep the first 32 valid unique tags.
    Ok(normalize_tags(
        spec.tags.iter().filter_map(|tag| valid_tag(tag).ok()),
    ))
}

#[derive(Serialize)]
pub struct ResearchLabel {
    kind: LabelKind,
    id: String,
    tags: Vec<String>,
    archived: bool,
    archived_at: Option<String>,
    archived_by: Option<Actor>,
    updated_at: Option<String>,
}

struct LabelRow {
    id: String,
    tags_json: Option<String>,
    spec_json: Option<String>,
    archived_at: Option<String>,
    archived_by: Option<String>,
    updated_at: Option<String>,
}

impl LabelRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            tags_json: row.get(1)?,
            spec_json: row.get(2)?,
            archived_at: row.get(3)?,
            archived_by: row.get(4)?,
            updated_at: row.get(5)?,
        })
    }

    fn into_label(self, kind: LabelKind) -> Result<ResearchLabel> {
        let tags = match (self.tags_json, self.spec_json) {
            (Some(tags), _) => serde_json::from_str(&tags)?,
            (None, Some(spec)) => inherited_tags(&spec)?,
            (None, None) => Vec::new(),
        };
        let archived_by = match self.archived_by.as_deref() {
            Some("agent") => Some(Actor::Agent),
            Some("human") => Some(Actor::Human),
            None => None,
            Some(actor) => anyhow::bail!("invalid stored archive actor: {actor}"),
        };
        Ok(ResearchLabel {
            kind,
            id: self.id,
            tags,
            archived: self.archived_at.is_some(),
            archived_at: self.archived_at,
            archived_by,
            updated_at: self.updated_at,
        })
    }
}

fn actor_name(actor: Actor) -> &'static str {
    match actor {
        Actor::Agent => "agent",
        Actor::Human => "human",
    }
}

fn label_query(kind: LabelKind, single: bool) -> String {
    let (table, id, spec) = match kind {
        LabelKind::Factor => (
            "factors",
            "id",
            "CASE WHEN l.id IS NULL THEN item.spec_json END",
        ),
        LabelKind::Run => ("runs", "run_id", "NULL"),
    };
    let filter = if single {
        format!("WHERE item.{id} = ?2")
    } else {
        format!("WHERE (?2 OR l.archived_at IS NULL) ORDER BY item.{id}")
    };
    format!(
        "SELECT item.{id}, l.tags_json, {spec}, l.archived_at, l.archived_by, l.updated_at
         FROM {table} AS item
         LEFT JOIN research_labels AS l ON l.kind = ?1 AND l.id = item.{id}
         {filter}"
    )
}

impl Store {
    pub fn list_labels(
        &self,
        kind: Option<LabelKind>,
        tag: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<ResearchLabel>> {
        let tag = tag.map(|tag| tag.trim().to_lowercase());
        let mut labels = Vec::new();
        let conn = self.readers.borrow();
        let tx = conn.unchecked_transaction()?;
        let kinds = kind
            .as_ref()
            .map(std::slice::from_ref)
            .unwrap_or(&[LabelKind::Factor, LabelKind::Run]);
        for kind in kinds {
            let query = label_query(*kind, false);
            let mut stmt = tx.prepare(&query)?;
            let rows = stmt.query_map(params![kind.as_str(), include_archived], LabelRow::read)?;
            for row in rows {
                let label = row?.into_label(*kind)?;
                if tag.as_ref().is_none_or(|tag| {
                    label
                        .tags
                        .iter()
                        .any(|candidate| candidate.to_lowercase() == *tag)
                }) {
                    labels.push(label);
                }
            }
        }
        tx.commit()?;
        Ok(labels)
    }

    pub fn patch_label(
        &self,
        kind: LabelKind,
        id: &str,
        tags: Option<LabelTags>,
        archived: Option<bool>,
        actor: Actor,
    ) -> Result<Option<ResearchLabel>> {
        anyhow::ensure!(
            tags.is_some() || archived.is_some(),
            "provide tags or archived"
        );
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let Some(row) = tx
            .query_row(
                &label_query(kind, true),
                params![kind.as_str(), id],
                LabelRow::read,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut label = row.into_label(kind)?;
        let now = chrono::Utc::now().to_rfc3339();
        if let Some(tags) = tags {
            label.tags = tags.0;
        }
        if let Some(archived) = archived {
            label.archived = archived;
            label.archived_at = archived.then(|| now.clone());
            label.archived_by = archived.then_some(actor);
        }
        label.updated_at = Some(now);
        tx.execute(
            "INSERT INTO research_labels (kind, id, tags_json, archived_at, archived_by, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(kind, id) DO UPDATE SET tags_json = excluded.tags_json,
                 archived_at = excluded.archived_at, archived_by = excluded.archived_by,
                 updated_at = excluded.updated_at",
            params![
                kind.as_str(), id, serde_json::to_string(&label.tags)?, label.archived_at,
                label.archived_by.map(actor_name), label.updated_at
            ],
        )?;
        tx.commit()?;
        Ok(Some(label))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn previously_initialized_workspace_gains_labels_without_a_version_change() {
        let dir = std::env::temp_dir().join(format!("qb-labels-store-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir).unwrap();
        let db = dir.join("state.sqlite");
        let version = |conn: &Connection| {
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap()
        };
        let factor = store.list_factors().unwrap().remove(0);
        drop(store);
        let conn = Connection::open(&db).unwrap();
        conn.execute("DROP TABLE research_labels", []).unwrap();
        let old_version = version(&conn);
        drop(conn);

        for archive in [true, false] {
            let store = Store::open(&dir).unwrap();
            assert_eq!(version(&store.readers.borrow()), old_version);
            let kind = LabelKind::Factor;
            if archive {
                let label = store
                    .patch_label(kind, &factor.id, None, Some(true), Actor::Human)
                    .unwrap()
                    .unwrap();
                assert_eq!(label.tags, factor.tags);
            }
            let labels = store.list_labels(Some(kind), None, true).unwrap();
            assert!(
                labels
                    .iter()
                    .any(|label| label.id == factor.id && label.archived)
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inherited_tags_discard_invalid_values_and_keep_first_valid_spellings() {
        let mut tags = vec!["  É ".into(), "é".into(), "".into(), "a,b".into()];
        tags.extend((0..32).map(|i| format!("tag{i}")));
        let spec = FactorSpec {
            tags,
            ..serde_json::from_value(serde_json::json!({
                "id":"factor", "name":"Factor", "source":{"type":"dsl","expression":"close"}
            }))
            .unwrap()
        };
        let tags = inherited_tags(&serde_json::to_string(&spec).unwrap()).unwrap();
        assert_eq!(tags.len(), 32);
        assert_eq!(tags[0], "É");
        assert_eq!(tags[31], "tag30");
    }
}
