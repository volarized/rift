//! The projections a generation serves.
//!
//! A generation holds the paths it changed, over those of its parents. A query needs the
//! nearest projection of every path, so each checkout keeps that set beside its head. The
//! transaction that moves the head writes the paths moved since the former one, and a query
//! looks up the rows it matched. A generation no checkout has as its head, as a retained
//! commit or the head of an earlier read, derives the set from its parents.

use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

/// The documents of earlier projections the set serves, by the runs that name them. Only an
/// edited large file has any.
macro_rules! kept {
    () => {
        ", kept AS MATERIALIZED (
            SELECT live.path,r.origin,r.first,r.last,r.shift
            FROM repo_lexical_projections v CROSS JOIN live CROSS JOIN repo_lexical_runs r
            WHERE v.kept>0 AND live.lexical=v.id AND r.projection=v.id
        )"
    };
}

const STORED: &str = concat!(
    "WITH live AS NOT MATERIALIZED (SELECT path,lexical FROM repo_live WHERE view=?1 AND lexical IS NOT NULL)",
    kept!()
);

// Only the paths already written are known current. Never rank a
// parent row for a path whose cold batch has yet to run.
const STAGED: &str = concat!(
    "WITH live AS NOT MATERIALIZED (SELECT path,lexical FROM repo_paths WHERE generation=?1 AND lexical IS NOT NULL)",
    kept!()
);

// Filtering a missing or replaced projection before the window would resurrect a parent.
const DERIVED: &str = concat!(
    "WITH RECURSIVE ancestors(id,depth) AS (
    VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM ancestors a
    JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
), ranked AS (
    SELECT p.path,p.generation,p.source,p.lexical,row_number() OVER (PARTITION BY p.path ORDER BY a.depth) AS ordinal
    FROM ancestors a JOIN repo_paths p ON p.generation=a.id
), live AS MATERIALIZED (
    SELECT path,lexical FROM ranked WHERE ordinal=1 AND lexical IS NOT NULL
)",
    kept!()
);

/// Joins each document `d` with the set and drops the ones it does not serve. A served
/// document belongs to a projection of the set or to one of its kept runs, never to both:
/// the set has one projection per path. A query appends its further conditions.
pub(super) const SERVED: &str = " LEFT JOIN live ON live.lexical=d.projection
    LEFT JOIN kept ON kept.origin=d.projection AND kept.first<=d.id AND kept.last>=d.id
    WHERE (live.path IS NOT NULL OR kept.path IS NOT NULL)";

/// The path a served document is found at.
pub(super) const PATH: &str = "coalesce(live.path,kept.path)";

/// The first byte of a served document in its file.
pub(super) const OFFSET: &str = "d.byte_offset+coalesce(kept.shift,0)";

/// What the projections of one set hold together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Totals {
    pub(super) documents: i64,
    pub(super) tokens: i64,
    pub(super) file_rows: i64,
}

impl Totals {
    fn read(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            documents: row.get(first)?,
            tokens: row.get(first + 1)?,
            file_rows: row.get(first + 2)?,
        })
    }
}

/// How a query reads the projections one generation serves.
#[derive(Debug, Clone, Copy)]
pub(super) struct Live {
    /// The `WITH` clause that names them `live(path,lexical)`, and the runs of documents they
    /// keep `kept`. A query appends its own expressions to it and reads both through
    /// [`SERVED`].
    pub(super) with: &'static str,
    /// The value the clause reads as `?1`.
    pub(super) key: i64,
    pub(super) totals: Totals,
}

impl Live {
    /// The set of `generation`: the stored one while a checkout has it as its head.
    pub(super) fn of(db: &Connection, generation: i64) -> rusqlite::Result<Self> {
        // Two checkouts at one generation serve the same set.
        let stored = db
            .prepare_cached(
                "SELECT id,documents,tokens,file_rows FROM repo_views
                 WHERE generation=?1 LIMIT 1",
            )?
            .query_row([generation], |row| {
                Ok(Self {
                    with: STORED,
                    key: row.get(0)?,
                    totals: Totals::read(row, 1)?,
                })
            })
            .optional()?;
        if let Some(stored) = stored {
            return Ok(stored);
        }
        Self::derived(db, generation)
    }

    /// The set of `generation`, taken from its paths and those of its parents.
    pub(super) fn derived(db: &Connection, generation: i64) -> rusqlite::Result<Self> {
        let staging = db
            .prepare_cached("SELECT 1 FROM repo_stages WHERE generation=?1 AND edited IS NOT NULL")?
            .exists([generation])?;
        let with = if staging { STAGED } else { DERIVED };
        let totals = db
            .prepare_cached(&format!(
                "{with}
                SELECT coalesce(sum(v.documents),0),coalesce(sum(v.tokens),0),
                coalesce(sum(v.file_rows),0)
                FROM live JOIN repo_lexical_projections v ON v.id=live.lexical"
            ))?
            .query_row([generation], |row| Totals::read(row, 0))?;
        Ok(Self {
            with,
            key: generation,
            totals,
        })
    }
}

/// Moves the stored set of the checkout `view` from `former`, the head it held, to
/// `generation`, in the transaction that selects it.
///
/// The paths written after `former` are replaced, oldest generation first. A checkout
/// without a former head, and one whose new head does not descend from it, takes every path
/// of the new head's line.
///
/// The generation counts its documents without this set. A set that holds another number of
/// them would leave files out of every search, so it is written again from the whole line.
pub(crate) fn follow(
    tx: &Transaction<'_>,
    view: i64,
    former: Option<i64>,
    generation: i64,
) -> rusqlite::Result<()> {
    advance(tx, view, former, generation)?;
    let agrees: bool = tx
        .prepare_cached(
            "SELECT documents=(SELECT documents FROM repo_generations WHERE id=?2)
             FROM repo_views WHERE id=?1",
        )?
        .query_row([view, generation], |row| row.get(0))?;
    if agrees {
        return Ok(());
    }
    rewrite(tx, view, generation)
}

/// Writes the stored set of every checkout again that differs from the one the line of its
/// head gives. It reads every path of every head, which a compaction can afford and a
/// publication cannot.
pub(crate) fn repair(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let heads = tx
        .prepare("SELECT id,generation FROM repo_views")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
    let mut differs = tx.prepare(&format!(
        "{DERIVED}, files AS (
            SELECT path,generation,lexical FROM ranked WHERE ordinal=1 AND source IS NOT NULL
        ), stored AS (SELECT path,generation,lexical FROM repo_live WHERE view=?2)
        SELECT EXISTS(SELECT * FROM files EXCEPT SELECT * FROM stored)
            OR EXISTS(SELECT * FROM stored EXCEPT SELECT * FROM files)
            OR (SELECT documents,tokens,file_rows FROM repo_views WHERE id=?2) IS NOT (
                SELECT coalesce(sum(v.documents),0),coalesce(sum(v.tokens),0),
                    coalesce(sum(v.file_rows),0)
                FROM live JOIN repo_lexical_projections v ON v.id=live.lexical)"
    ))?;
    for (view, generation) in heads {
        if differs.query_row([generation, view], |row| row.get(0))? {
            rewrite(tx, view, generation)?;
        }
    }
    Ok(())
}

/// Takes the whole set of `view` from the line of its head, and the document count of the
/// head from the set, so that the two agree from the next publication on.
fn rewrite(tx: &Transaction<'_>, view: i64, generation: i64) -> rusqlite::Result<()> {
    rift_tracing::warn!(
        component = "index",
        operation = "index.repository_live_rewrite",
        view,
        generation,
        "the stored projections of a checkout did not match its head and are written again"
    );
    advance(tx, view, None, generation)?;
    tx.execute(
        "UPDATE repo_generations SET documents=(SELECT documents FROM repo_views WHERE id=?1)
         WHERE id=?2",
        [view, generation],
    )?;
    Ok(())
}

/// Replaces what the generations after `former` wrote, or the whole set without it.
fn advance(
    tx: &Transaction<'_>,
    view: i64,
    former: Option<i64>,
    generation: i64,
) -> rusqlite::Result<()> {
    let mut steps = Vec::new();
    let mut next = Some(generation);
    {
        let mut parent = tx.prepare_cached("SELECT parent FROM repo_generations WHERE id=?1")?;
        while let Some(id) = next.filter(|id| Some(*id) != former) {
            steps.push(id);
            next = parent.query_row([id], |row| row.get(0))?;
        }
    }
    if next.is_none() {
        tx.execute("DELETE FROM repo_live WHERE view=?1", [view])?;
        tx.execute(
            "UPDATE repo_views SET documents=0,tokens=0,file_rows=0,dead=0,depth=-1 WHERE id=?1",
            [view],
        )?;
    }
    // What the set holds at the paths one generation wrote.
    let mut held = tx.prepare_cached(
        "SELECT coalesce(sum(v.documents),0),coalesce(sum(v.tokens),0),
            coalesce(sum(v.file_rows),0)
         FROM repo_paths p CROSS JOIN repo_live l CROSS JOIN repo_lexical_projections v
         WHERE p.generation=?2 AND l.view=?1 AND l.path=p.path AND v.id=l.lexical",
    )?;
    let mut leave = tx.prepare_cached(
        "DELETE FROM repo_live WHERE view=?1 AND path IN
            (SELECT path FROM repo_paths WHERE generation=?2)",
    )?;
    let mut enter = tx.prepare_cached(
        "INSERT INTO repo_live(view,path,generation,lexical)
         SELECT ?1,path,generation,lexical FROM repo_paths WHERE generation=?2 AND source IS NOT NULL",
    )?;
    let mut count = tx.prepare_cached(
        "UPDATE repo_views SET documents=documents+?2,tokens=tokens+?3,file_rows=file_rows+?4,
         depth=depth+1,dead=dead+max(0,?5-coalesce((
            SELECT sum(v.kept) FROM repo_paths p JOIN repo_lexical_projections v ON p.lexical=v.id
            WHERE p.generation=?6),0))
         WHERE id=?1",
    )?;
    for step in steps.into_iter().rev() {
        let before = held.query_row([view, step], |row| Totals::read(row, 0))?;
        leave.execute([view, step])?;
        enter.execute([view, step])?;
        let after = held.query_row([view, step], |row| Totals::read(row, 0))?;
        count.execute(params![
            view,
            after.documents - before.documents,
            after.tokens - before.tokens,
            after.file_rows - before.file_rows,
            before.documents,
            step
        ])?;
    }
    Ok(())
}
