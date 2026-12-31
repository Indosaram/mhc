use super::{entries, values::ValueError};
use maho_agent::harness::session::{BranchOrder, StorageBranchScan};
use maho_agent::harness::session::{Entry, EntryStructure};
use rusqlite::{Connection, OptionalExtension, params};

pub fn scan_branch(
    db: &Connection,
    session: &str,
    query: &StorageBranchScan,
) -> Result<Vec<Entry>, ValueError> {
    // PERF-DIVERGENCE(senpi): upstream runs a two-pass ID scan followed by `read_entries` and a `BTreeMap` re-sort. Because the segment query already joins `entries e`, we project and decode full `Entry` rows directly in segment `b.entry_seq` order in a single pass. Identical rows and order.
    scan_branch_rows(
        db,
        session,
        query,
        "e.id,e.parent_id,e.seq,e.type,e.custom_type,e.timestamp,e.payload",
        entries::extract_raw_entry_row,
        entries::decode_raw_entry_row,
    )
}
pub fn scan_branch_structure(
    db: &Connection,
    session: &str,
    query: &StorageBranchScan,
) -> Result<Vec<EntryStructure>, ValueError> {
    // PERF-DIVERGENCE(senpi): upstream runs a two-pass ID scan followed by N+1 `read_entry_structures` queries. We project `EntryStructure` columns directly from the already-joined `entries e` table in a single pass. Identical rows and order.
    scan_branch_rows(
        db,
        session,
        query,
        "e.id,e.parent_id,e.seq,e.type,e.custom_type,e.timestamp",
        entries::extract_raw_entry_structure_row,
        entries::decode_raw_entry_structure_row,
    )
}
fn scan_branch_rows<Raw, Out>(
    db: &Connection,
    session: &str,
    query: &StorageBranchScan,
    select_columns: &str,
    extract: fn(&rusqlite::Row<'_>) -> rusqlite::Result<Raw>,
    decode: fn(Raw) -> Result<Out, ValueError>,
) -> Result<Vec<Out>, ValueError> {
    let (mut branch, mut upper) = db
        .prepare_cached("SELECT b.branch_id,b.entry_seq FROM branch_entries b JOIN branch_meta m ON m.session_id=b.session_id AND m.branch_id=b.branch_id WHERE b.session_id=?1 AND b.entry_id=?2 AND ((m.base_seq IS NULL AND b.entry_seq>0) OR (m.base_seq IS NOT NULL AND b.entry_seq>m.base_seq)) AND b.entry_seq<=m.tip_seq ORDER BY m.tip_seq DESC,b.branch_id LIMIT 1")?
        .query_row(params![session, query.start], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
    let mut segments = Vec::new();
    loop {
        let (base, lower) = db
            .prepare_cached("SELECT base_branch_id,base_seq FROM branch_meta WHERE session_id=?1 AND branch_id=?2")?
            .query_row(params![session, branch], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                ))
            })?;
        segments.push((branch, lower.unwrap_or(0), upper));
        if let Some(base) = base {
            branch = base;
            upper = lower.ok_or_else(|| {
                ValueError::Options("Branch has base branch without base_seq".into())
            })?;
        } else {
            break;
        }
    }
    let oldest = query.order == Some(BranchOrder::OldestFirst);
    if oldest {
        segments.reverse();
    }
    let entry_type = query
        .entry_type
        .map(serde_json::to_value)
        .transpose()?
        .and_then(|v| v.as_str().map(str::to_owned));
    let stop_type = query
        .stop_at_type
        .map(serde_json::to_value)
        .transpose()?
        .and_then(|v| v.as_str().map(str::to_owned));
    let mut output = Vec::new();
    let limit = query.limit.unwrap_or(usize::MAX);
    let cursor = query.cursor.map(|c| c.seq);
    let aggregate = if oldest { "MIN" } else { "MAX" };
    let order = if oldest { "ASC" } else { "DESC" };
    let cursor_filter = if oldest {
        "b.entry_seq>?8"
    } else {
        "b.entry_seq<?8"
    };
    let has_stop = stop_type.is_some() || query.stop_at_id.is_some();
    for (branch, lower, upper) in segments {
        if output.len() >= limit {
            break;
        }
        // PERF-DIVERGENCE(senpi): upstream re-prepares this SQL on every segment and executes it even when neither stop_at_type nor stop_at_id is set; we skip the query when both are None (the predicate is identically FALSE) and reuse the connection's statement cache otherwise. Rows are identical.
        let stop = if has_stop {
            db.prepare_cached(&format!("SELECT {aggregate}(entry_seq) FROM branch_entries WHERE session_id=?1 AND branch_id=?2 AND entry_seq>?3 AND entry_seq<=?4 AND ((?5 IS NOT NULL AND entry_type=?5) OR (?6 IS NOT NULL AND entry_id=?6))"))?
                .query_row(params![session, branch, lower, upper, stop_type, query.stop_at_id], |row| {
                    row.get::<_, Option<i64>>(0)
                })?
        } else {
            None
        };
        let (lower, upper) = if let Some(stop) = stop {
            if oldest {
                (lower, stop)
            } else {
                (lower.max(stop - 1), upper)
            }
        } else {
            (lower, upper)
        };
        let remaining = i64::try_from(limit - output.len()).unwrap_or(i64::MAX);
        // PERF-DIVERGENCE(senpi): upstream selects only `b.entry_id` and re-queries `entries` in a second pass; we project the needed `entries` columns directly in this cached segment join. Rows and order are identical.
        let mut statement = db.prepare_cached(&format!("SELECT {select_columns} FROM branch_entries b CROSS JOIN entries e ON e.session_id=b.session_id AND e.id=b.entry_id WHERE b.session_id=?1 AND b.branch_id=?2 AND b.entry_seq>?3 AND b.entry_seq<=?4 AND (?5 IS NULL OR b.entry_type=?5) AND (?6 IS NULL OR e.custom_type=?6) AND (?8 IS NULL OR {cursor_filter}) ORDER BY b.entry_seq {order} LIMIT ?7"))?;
        let rows = statement.query_map(
            params![
                session,
                branch,
                lower,
                upper,
                entry_type,
                query.custom_type,
                remaining,
                cursor
            ],
            extract,
        )?;
        for row in rows {
            output.push(decode(row?)?);
        }
        if stop.is_some() {
            break;
        }
    }
    Ok(output)
}

pub fn append_to_branch_index(
    db: &Connection,
    session: &str,
    entry: &Entry,
) -> Result<(), ValueError> {
    let kind = serde_json::to_value(entry.entry_type())?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let existing = if let Some(parent) = &entry.parent_id {
        // PERF-DIVERGENCE(senpi): upstream re-parses this lookup per write; we use the prepared-statement cache. Same SQL, same row.
        db.prepare_cached(
            "SELECT branch_id FROM branch_meta WHERE session_id=?1 AND tip_entry_id=?2",
        )?
        .query_row(params![session, parent], |row| row.get::<_, String>(0))
        .optional()?
    } else {
        None
    };
    if let Some(branch) = existing {
        // PERF-DIVERGENCE(senpi): upstream re-parses these statements per write; we use the connection's prepared-statement cache. Same SQL, same rows.
        db.prepare_cached("INSERT INTO branch_entries (session_id,branch_id,entry_id,entry_seq,entry_type) VALUES (?1,?2,?3,?4,?5)")?.execute(params![session,branch,entry.id,entry.seq,kind])?;
        db.prepare_cached("UPDATE branch_meta SET tip_entry_id=?1,tip_seq=?2 WHERE session_id=?3 AND branch_id=?4")?.execute(params![entry.id,entry.seq,session,branch])?;
        return Ok(());
    }
    // PERF-DIVERGENCE(senpi): upstream decodes every entry of the session to walk the parent chain; we walk it with one indexed id/parent/seq/type lookup per hop. Same ancestor list, same error.
    let mut ancestry: Vec<(String, i64, String)> = Vec::new();
    if let Some(parent) = &entry.parent_id {
        let mut lookup = db.prepare_cached(
            "SELECT parent_id,seq,type FROM entries WHERE session_id=?1 AND id=?2",
        )?;
        let mut current = Some(parent.clone());
        while let Some(id) = current {
            let (next, seq, kind) = lookup
                .query_row(params![session, id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .optional()?
                .ok_or_else(|| ValueError::Options(format!("Branch cache missing entry {id}")))?;
            ancestry.push((id, seq, kind));
            current = next;
        }
    }
    // The `type` column holds the serde tag of `EntryKind`, so "compaction" is `EntryType::Compaction`.
    let compaction = ancestry.iter().find(|e| e.2 == "compaction");
    let base = if let Some(compaction) = compaction {
        Some(db.query_row("SELECT b.branch_id,b.entry_seq FROM branch_entries b JOIN branch_meta m ON m.session_id=b.session_id AND m.branch_id=b.branch_id WHERE b.session_id=?1 AND b.entry_id=?2 AND ((m.base_seq IS NULL AND b.entry_seq>0) OR (m.base_seq IS NOT NULL AND b.entry_seq>m.base_seq)) AND b.entry_seq<=m.tip_seq ORDER BY m.tip_seq DESC,b.branch_id LIMIT 1",params![session,compaction.0],|row|Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?)))?)
    } else {
        None
    };
    db.prepare_cached("INSERT INTO branch_meta (session_id,branch_id,tip_entry_id,tip_seq,base_branch_id,base_seq) VALUES (?1,?2,?2,?3,?4,?5)")?.execute(params![session,entry.id,entry.seq,base.as_ref().map(|b|&b.0),base.as_ref().map(|b|b.1)])?;
    for ancestor in ancestry
        .into_iter()
        .rev()
        .filter(|e| base.as_ref().is_none_or(|b| e.1 > b.1))
    {
        let kind = ancestor.2;
        db.prepare_cached("INSERT INTO branch_entries (session_id,branch_id,entry_id,entry_seq,entry_type) VALUES (?1,?2,?3,?4,?5)")?.execute(params![session,entry.id,ancestor.0,ancestor.1,kind])?;
    }
    db.prepare_cached("INSERT INTO branch_entries (session_id,branch_id,entry_id,entry_seq,entry_type) VALUES (?1,?2,?3,?4,?5)")?.execute(params![session,entry.id,entry.id,entry.seq,kind])?;
    Ok(())
}
