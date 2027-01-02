use super::links::{self, Row};
use crate::{Agent, Exclusions, Result, SessionKey};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// An indexed session with the parent from the shared summaries or its own database.
pub(super) struct Indexed {
    pub(super) namespace: String,
    pub(super) id: String,
    pub(super) source: String,
    pub(super) parent: Option<String>,
}

fn indexed(connection: &Connection, namespace: Option<&str>) -> Result<Vec<Indexed>> {
    let chosen = links::in_namespace(namespace);
    Ok(connection
        .prepare(&format!(
            "SELECT namespace,id,source,
               CASE json_extract(metadata,'$.parent.agent') WHEN ?2
                 THEN json_extract(metadata,'$.parent.id') END
             FROM sessions WHERE {chosen} AND agent=?2"
        ))?
        .query_map((namespace, Agent::Antigravity.as_str()), |row| {
            Ok(Indexed {
                namespace: row.get(0)?,
                id: row.get(1)?,
                source: row.get(2)?,
                parent: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[derive(Default)]
struct Lineage {
    parent: Option<String>,
    root: Option<String>,
    /// Whether the conversation's own database was read for it.
    read: bool,
    /// Whether it includes the parent from the shared summaries.
    indexed: bool,
}

/// `None` for a file outside every folder, such as an archived copy or one redirected through a
/// symbolic link.
type Store = Option<PathBuf>;

/// Slugline shows no text of a conversation with more ancestors than this.
const MAX_LINEAGE: usize = 64;

/// What the index knows of each Antigravity conversation's parent and root, by namespace and folder.
#[derive(Default)]
pub(super) struct Lineages(BTreeMap<String, BTreeMap<Store, BTreeMap<String, Lineage>>>);

impl Lineages {
    pub(super) fn load<'a>(
        connection: &Connection,
        namespace: Option<&str>,
        rows: impl IntoIterator<Item = &'a Row>,
        store: impl FnMut(&str, &Path) -> Store,
    ) -> Result<Self> {
        Ok(Self::new(indexed(connection, namespace)?, rows, store))
    }

    fn new<'a>(
        sessions: Vec<Indexed>,
        rows: impl IntoIterator<Item = &'a Row>,
        mut store: impl FnMut(&str, &Path) -> Store,
    ) -> Self {
        let mut all = Self::default();
        for row in rows {
            let Some(links) = &row.links else { continue };
            let id = |key: &Option<SessionKey>| key.as_ref().map(|key| key.id.clone());
            let lineage = Lineage {
                parent: id(&links.parent),
                root: id(&links.root),
                read: true,
                indexed: false,
            };
            all.0
                .entry(row.namespace.clone())
                .or_default()
                .entry(store(&row.namespace, Path::new(&row.database)))
                .or_default()
                .insert(row.id.clone(), lineage);
        }
        for session in sessions {
            let store = store(&session.namespace, Path::new(&session.source));
            let stores = all.0.entry(session.namespace).or_default();
            stores.entry(store.clone()).or_default();
            // An archived copy belongs to no folder and is hidden if any of them hides it.
            for (_, lineages) in stores
                .iter_mut()
                .filter(|(own, _)| store.is_none() || **own == store)
            {
                let lineage = lineages.entry(session.id.clone()).or_default();
                lineage.indexed = true;
                if session.parent.is_some() {
                    lineage.parent.clone_from(&session.parent);
                }
            }
        }
        all
    }

    /// As in Slugline, a conversation is hidden if its parent or root is listed by ID, or if its
    /// parent is hidden. Slugline ends the walk at an ancestor whose files are listed and after
    /// `MAX_LINEAGE` ancestors; this does not, so it can only hide more.
    pub(super) fn hidden(&self, exclusions: &Exclusions) -> Hidden {
        Hidden(
            self.0
                .iter()
                .map(|(namespace, stores)| {
                    let stores = stores
                        .iter()
                        .map(|(store, lineages)| (store.clone(), hidden(lineages, exclusions)))
                        .collect();
                    (namespace.clone(), stores)
                })
                .collect(),
        )
    }

    /// Whether everything is known about the conversation and its ancestors, up to one without a
    /// parent. Files outside every folder count as one folder here.
    pub(super) fn complete(&self, namespace: &str, store: Option<&Path>, id: &str) -> bool {
        let store = store.map(Path::to_path_buf);
        let Some(lineages) = self.0.get(namespace).and_then(|stores| stores.get(&store)) else {
            return false;
        };
        let mut next = Some(id);
        for _ in 0..=MAX_LINEAGE + 1 {
            let Some(id) = next else { return true };
            let known = lineages.get(id).filter(|own| own.read && own.indexed);
            let Some(lineage) = known else { return false };
            next = lineage.parent.as_deref();
        }
        false
    }
}

fn hidden(
    lineages: &BTreeMap<String, Lineage>,
    exclusions: &Exclusions,
) -> BTreeMap<String, SessionKey> {
    let mut children = BTreeMap::<&str, Vec<&str>>::new();
    let mut listed = BTreeMap::<&str, Option<SessionKey>>::new();
    let mut pending = Vec::new();
    for (id, lineage) in lineages {
        if let Some(parent) = &lineage.parent {
            children.entry(parent).or_default().push(id);
        }
        let ancestor = [&lineage.root, &lineage.parent]
            .into_iter()
            .flatten()
            .find_map(|id| {
                listed
                    .entry(id)
                    .or_insert_with(|| {
                        Some(links::conversation(id.clone())).filter(|key| exclusions.lists(key))
                    })
                    .clone()
            });
        pending.extend(ancestor.map(|ancestor| (id.as_str(), ancestor)));
    }
    let mut hidden = BTreeMap::new();
    while let Some((id, ancestor)) = pending.pop() {
        if hidden.contains_key(id) {
            continue;
        }
        for child in children.get(id).into_iter().flatten() {
            pending.push((child, ancestor.clone()));
        }
        hidden.insert(id.to_owned(), ancestor);
    }
    hidden
}

#[derive(Default)]
pub(super) struct Hidden(BTreeMap<String, BTreeMap<Store, BTreeMap<String, SessionKey>>>);

impl Hidden {
    /// A file outside every folder is hidden if the conversation is hidden in any of them.
    pub(super) fn matching(
        &self,
        namespace: &str,
        store: Option<&Path>,
        id: &str,
    ) -> Result<Exclusions> {
        let ancestor = self.0.get(namespace).and_then(|stores| {
            stores
                .iter()
                .filter(|(own, _)| store.is_none() || own.as_deref() == store)
                .find_map(|(_, hidden)| hidden.get(id))
        });
        ancestor.map_or_else(
            || Ok(Exclusions::default()),
            |ancestor| Ok(Exclusions::new([ancestor.clone()].into(), [])?),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::links::tests::row;

    const FIRST: &str = "/first/conversations";
    const SECOND: &str = "/second/conversations";

    fn folder(_: &str, path: &Path) -> Store {
        ["/first", "/second"]
            .iter()
            .find(|folder| path.starts_with(folder))
            .map(PathBuf::from)
    }

    fn child(id: &str, source: &str, parent: &str) -> Indexed {
        Indexed {
            namespace: "ns".into(),
            id: id.into(),
            source: source.into(),
            parent: Some(parent.into()),
        }
    }

    fn listing(id: &str) -> Exclusions {
        Exclusions::new([links::conversation(id.into())].into(), []).unwrap()
    }

    fn hides(sessions: Vec<Indexed>, rows: &[Row], store: Option<&str>, id: &str) -> bool {
        let store = store.map(Path::new);
        let hidden = Lineages::new(sessions, rows, folder).hidden(&listing("top"));
        !hidden.matching("ns", store, id).unwrap().is_empty()
    }

    macro_rules! hiding {
        ($($name:ident: $children:expr, $rows:expr, $store:expr => $hidden:expr;)*) => {$(
            #[test]
            fn $name() {
                assert_eq!(hides($children, &$rows, $store, "leaf"), $hidden);
            }
        )*};
    }

    hiding! {
        a_listed_parent_hides:
            vec![], [row(FIRST, "leaf", Some("top"), None)], Some("/first") => true;
        a_listed_root_hides:
            vec![], [row(FIRST, "leaf", None, Some("top"))], Some("/first") => true;
        a_listed_grandparent_hides:
            vec![], [row(FIRST, "leaf", Some("mid"), None), row(FIRST, "mid", Some("top"), None)],
            Some("/first") => true;
        the_root_of_a_parent_hides:
            vec![], [row(FIRST, "leaf", Some("mid"), None), row(FIRST, "mid", None, Some("top"))],
            Some("/first") => true;
        a_root_that_descends_from_a_listed_conversation_does_not_hide:
            vec![], [row(FIRST, "leaf", None, Some("mid")), row(FIRST, "mid", Some("top"), None)],
            Some("/first") => false;
        the_parent_of_the_session_overrides_that_of_its_database:
            vec![child("leaf", "/first/conversations/leaf.db", "other")],
            [row(FIRST, "leaf", Some("top"), None)], Some("/first") => false;
        a_session_without_links_is_hidden_by_its_parent:
            vec![child("leaf", "/first/brain/leaf", "top")], [], Some("/first") => true;
        a_session_leads_through_links:
            vec![child("leaf", "/first/brain/leaf", "mid")],
            [row(FIRST, "mid", Some("top"), None)], Some("/first") => true;
        links_of_another_folder_do_not_hide:
            vec![child("leaf", "/first/brain/leaf", "mid")],
            [row(SECOND, "mid", Some("top"), None)], Some("/first") => false;
        an_archived_session_is_hidden_by_any_folder:
            vec![child("leaf", "/archive/leaf", "mid")],
            [row(FIRST, "mid", None, None), row(SECOND, "mid", Some("top"), None)], None => true;
        a_cycle_ends:
            vec![], [row(FIRST, "leaf", Some("mid"), None), row(FIRST, "mid", Some("leaf"), None)],
            Some("/first") => false;
    }

    #[test]
    fn links_of_another_namespace_do_not_hide() {
        let rows = [row(FIRST, "leaf", Some("top"), None)];
        let hidden = Lineages::new(Vec::new(), &rows, folder).hidden(&listing("top"));
        let store = Some(Path::new("/first"));
        let matching = hidden.matching("other", store, "leaf").unwrap();
        assert_eq!(matching, Exclusions::default());
    }

    fn alone(id: &str) -> Indexed {
        Indexed {
            parent: None,
            ..child(id, "/first/conversations", "")
        }
    }

    fn complete(sessions: Vec<Indexed>, rows: &[Row]) -> bool {
        let store = Some(Path::new("/first"));
        Lineages::new(sessions, rows, folder).complete("ns", store, "leaf")
    }

    /// `leaf` and so many ancestors, all with a session.
    fn chain(ancestors: usize) -> bool {
        let ids: Vec<_> = std::iter::once("leaf".to_owned())
            .chain((1..=ancestors).map(|at| at.to_string()))
            .collect();
        let rows: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(at, id)| row(FIRST, id, ids.get(at + 1).map(String::as_str), None))
            .collect();
        complete(ids.iter().map(|id| alone(id)).collect(), &rows)
    }

    #[test]
    fn links_up_to_a_conversation_without_a_parent_are_complete() {
        assert!(chain(1));
    }

    #[test]
    fn as_many_ancestors_as_slugline_follows_are_complete() {
        assert!(chain(MAX_LINEAGE));
    }

    #[test]
    fn more_ancestors_than_slugline_follows_are_not_complete() {
        assert!(!chain(MAX_LINEAGE + 1));
    }

    #[test]
    fn a_session_without_links_is_not_complete() {
        let sessions = vec![child("leaf", "/first/brain/leaf", "mid"), alone("mid")];
        assert!(!complete(sessions, &[row(FIRST, "mid", None, None)]));
    }

    #[test]
    fn an_ancestor_without_links_is_not_complete() {
        let rows = [row(FIRST, "leaf", Some("mid"), None)];
        assert!(!complete(vec![alone("leaf"), alone("mid")], &rows));
    }

    #[test]
    fn an_ancestor_without_a_session_is_not_complete() {
        let rows = [
            row(FIRST, "leaf", Some("mid"), None),
            row(FIRST, "mid", None, None),
        ];
        assert!(!complete(vec![alone("leaf")], &rows));
    }

    #[test]
    fn a_cycle_is_not_complete() {
        let rows = [
            row(FIRST, "leaf", Some("mid"), None),
            row(FIRST, "mid", Some("leaf"), None),
        ];
        assert!(!complete(vec![alone("leaf"), alone("mid")], &rows));
    }
}
