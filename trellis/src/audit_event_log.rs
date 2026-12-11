//! The `event-log` audit case: a plugin offering `EVENT_LOG` answers the
//! hub's queries as `docs/protocol.md` says (section 19).

use crate::audit::{CaseResultInner, Outcome};
use crate::hub::{Conn, Fixture, decode};
use flwrs_plugin::schema::protocol::{
    EventLogCancel, EventLogFilter, EventLogQuery, EventLogResult, capability::Enum as Capability,
    msg_code::Enum as MsgCode,
};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

pub(crate) async fn event_log(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, init, _) = f.accepted_with(&[Capability::EventLog]).await?;
    if !init.capabilities.contains(&(Capability::EventLog as i32)) {
        return Ok(Outcome::Pass); // nothing to check, as for live-feed
    }
    let text_search = init.event_log.is_some_and(|f| f.text_search);

    // A page, newest first: one result, done, in order.
    let page = ask(&mut conn, query(1, 10, true, false)).await?;
    expect_page(&page, 1, true)?;
    if page.log_id.is_empty() {
        return Err("the result has no log_id".into());
    }
    if page.entries.len() > 10 {
        return Err(format!("{} entries for limit 10", page.entries.len()));
    }
    ordered(&page, true)?;
    let page = ask(&mut conn, query(2, 10, false, false)).await?;
    expect_page(&page, 2, true)?;
    ordered(&page, false)?;

    // Refusals: a bad limit, and text search when it isn't offered.
    let refused = ask(&mut conn, query(3, 0, true, false)).await?;
    refusal(&refused, 3, "limit 0")?;
    if !text_search {
        let mut q = query(4, 10, true, false);
        q.filter = Some(EventLogFilter {
            text: "x".into(),
            ..Default::default()
        });
        let refused = ask(&mut conn, q).await?;
        refusal(&refused, 4, "text search it doesn't offer")?;
    }

    // A follow: the page (not done), then done once cancelled.
    let page = ask(&mut conn, query(5, 10, true, true)).await?;
    expect_page(&page, 5, false)?;
    conn.writer.send(&EventLogCancel { query_id: 5 }).await?;
    loop {
        let result = result(&mut conn).await?;
        if result.query_id != 5 {
            return Err(format!(
                "a result for query {} after the cancel",
                result.query_id
            ));
        }
        if !result.error.is_empty() {
            return Err(format!("the cancelled follow failed: {}", result.error));
        }
        if result.done {
            break;
        }
    }
    Ok(Outcome::Pass)
}

fn query(id: u64, limit: u32, newest_first: bool, follow: bool) -> EventLogQuery {
    EventLogQuery {
        query_id: id,
        filter: Some(EventLogFilter::default()),
        newest_first,
        limit,
        follow,
        max_payload_bytes: 0,
    }
}

async fn ask(conn: &mut Conn, query: EventLogQuery) -> Result<EventLogResult, String> {
    conn.writer.send(&query).await?;
    result(conn).await
}

/// The next EVENT_LOG_RESULT (other frames are skipped).
async fn result(conn: &mut Conn) -> Result<EventLogResult, String> {
    loop {
        match conn.reader.next(WAIT).await? {
            None => return Err("the plugin closed the connection".into()),
            Some(frame) if frame.code() == MsgCode::EventLogResult => return decode(&frame),
            Some(_) => {}
        }
    }
}

fn expect_page(result: &EventLogResult, id: u64, done: bool) -> Result<(), String> {
    if result.query_id != id {
        return Err(format!(
            "a result for query {} instead of {id}",
            result.query_id
        ));
    }
    if !result.error.is_empty() {
        return Err(format!("query {id} failed: {}", result.error));
    }
    if result.done != done {
        return Err(format!(
            "the page of {} query has done = {}",
            if done { "a" } else { "a following" },
            result.done
        ));
    }
    Ok(())
}

fn ordered(result: &EventLogResult, newest_first: bool) -> Result<(), String> {
    let seqs: Vec<u64> = result.entries.iter().map(|e| e.log_seq).collect();
    let in_order = seqs.windows(2).all(|w| {
        if newest_first {
            w[0] > w[1]
        } else {
            w[0] < w[1]
        }
    });
    if in_order {
        Ok(())
    } else {
        Err(format!("entries out of order: {seqs:?}"))
    }
}

fn refusal(result: &EventLogResult, id: u64, what: &str) -> Result<(), String> {
    if result.query_id != id || result.error.is_empty() || !result.done {
        return Err(format!(
            "a query with {what} wasn't refused (an error, done): {result:?}"
        ));
    }
    Ok(())
}
