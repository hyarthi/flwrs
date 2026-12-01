//! The in-memory index of a spool file's rows that are on disk only (not in
//! memory): the oldest of them listed by seq and size, the rest only counted.
//! Refills and `drop_oldest` plan from the list, so neither reads more of the
//! file than it uses; the queue's task lists more rows once the list runs
//! low (`index_max_events`, `refill_watermark`), or when `drop_oldest` needs
//! more candidates than are listed.

use sqlx::{Row, SqlitePool};
use std::collections::VecDeque;

/// Rows read per query while listing.
const LIST_CHUNK: usize = 4096;

#[derive(Default, Debug)]
pub(super) struct DiskIndex {
    /// The oldest rows on disk only, oldest first: each one's seq and size.
    rows: VecDeque<(i64, usize)>,
    rows_bytes: u64,
    /// The rows after those: on disk only, not listed.
    unlisted: u64,
    unlisted_bytes: u64,
    /// The highest seq accounted for outside `unlisted` (listed, in memory or
    /// gone): unlisted rows are the ones after it.
    through: i64,
    /// `drop_oldest` needs more candidates: list at least this many bytes more.
    wanted: Option<u64>,
}

/// Rows the task should list: those after `after`, up to `max_rows`, or
/// (for `drop_oldest`) until they add up to `want_bytes`.
pub(super) struct Listing {
    pub after: i64,
    pub max_rows: usize,
    pub want_bytes: Option<u64>,
}

impl DiskIndex {
    /// Nothing on disk only.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.unlisted == 0
    }

    /// The listed rows' sizes, oldest first (`drop_oldest`'s candidates after
    /// memory).
    pub fn sizes(&self) -> impl Iterator<Item = u64> + '_ {
        self.rows.iter().map(|(_, size)| *size as u64)
    }

    pub fn front(&self) -> Option<i64> {
        self.rows.front().map(|(seq, _)| *seq)
    }

    /// A row that isn't on disk only (it went to memory): later rows must
    /// not be mistaken for unlisted ones.
    pub fn passed(&mut self, seq: i64) {
        self.through = self.through.max(seq);
    }

    /// A row just written to the file, on disk only: listed while the list
    /// has room and nothing older is unlisted, else counted.
    pub fn written(&mut self, seq: i64, size: usize, max: usize) {
        if self.unlisted == 0 && self.rows.len() < max {
            self.rows.push_back((seq, size));
            self.rows_bytes += size as u64;
            self.through = self.through.max(seq);
        } else {
            self.unlisted += 1;
            self.unlisted_bytes += size as u64;
        }
    }

    /// Rows the file had at open, none of them listed yet.
    pub fn opened(&mut self, rows: u64, bytes: u64) {
        self.unlisted = rows;
        self.unlisted_bytes = bytes;
    }

    /// The oldest listed row, taken off the list (refilled, or missing).
    pub fn pop_front(&mut self) -> Option<(i64, usize)> {
        let row = self.rows.pop_front()?;
        self.rows_bytes -= row.1 as u64;
        Some(row)
    }

    /// The oldest `n` listed rows, taken off the list (evicted).
    pub fn drain_front(&mut self, n: usize) -> Vec<(i64, usize)> {
        let rows: Vec<(i64, usize)> = self.rows.drain(..n).collect();
        self.rows_bytes -= rows.iter().map(|(_, size)| *size as u64).sum::<u64>();
        rows
    }

    /// The listed rows a refill should read: the oldest ones that fit
    /// `room_events` and `room_bytes` (at least one with `at_least_one`), as
    /// the first and last seq. `None` if none fits.
    pub fn fitting(
        &self,
        room_events: usize,
        room_bytes: usize,
        at_least_one: bool,
    ) -> Option<(i64, i64)> {
        let first = self.front()?;
        let (mut last, mut n, mut bytes) = (None, 0usize, 0usize);
        for &(seq, size) in &self.rows {
            let fits = n < room_events && bytes + size <= room_bytes;
            if !fits && !(at_least_one && n == 0) {
                break;
            }
            (last, n, bytes) = (Some(seq), n + 1, bytes + size);
        }
        last.map(|last| (first, last))
    }

    /// Whether `drop_oldest`, short of candidates in memory (`in_memory`:
    /// count and bytes) and the list, would make room by also evicting the
    /// unlisted rows: then it asks for more to be listed. `fits` and `max` as
    /// for `evictions_needed`.
    pub fn unlisted_would_help(
        &self,
        in_memory: (usize, u64),
        max: Option<usize>,
        fits: impl Fn(u64, u64) -> bool,
    ) -> bool {
        let listed = in_memory.0 + self.rows.len();
        self.unlisted > 0
            && max.is_none_or(|max| listed < max)
            && fits(
                listed as u64 + self.unlisted,
                in_memory.1 + self.rows_bytes + self.unlisted_bytes,
            )
    }

    /// Asks the task to list at least `bytes` more.
    pub fn want(&mut self, bytes: u64) {
        self.wanted = Some(self.wanted.map_or(bytes, |b| b.max(bytes)).max(1));
    }

    /// What the task should list now, if anything: more for `drop_oldest`,
    /// or a top-up once the list is at or below the watermark.
    pub fn listing(&mut self, max: usize, watermark: f64) -> Option<Listing> {
        if self.unlisted == 0 {
            self.wanted = None;
            return None;
        }
        let after = self.through;
        if let Some(want_bytes) = self.wanted {
            return Some(Listing {
                after,
                max_rows: usize::MAX,
                want_bytes: Some(want_bytes),
            });
        }
        let low = self.rows.len() < max && self.rows.len() as f64 <= max as f64 * watermark;
        low.then(|| Listing {
            after,
            max_rows: max - self.rows.len(),
            want_bytes: None,
        })
    }

    /// The task listed `rows` (the next unlisted ones, oldest first). Returns
    /// the count and bytes of unlisted rows the file turned out not to have
    /// (can't happen for files we wrote): they're forgotten rather than asked
    /// for forever, and the caller takes them off its totals.
    pub fn listed(&mut self, rows: Vec<(i64, usize)>, asked: &Listing) -> (u64, u64) {
        if asked.want_bytes.is_some() {
            // Asked once; a push still short of room asks again.
            self.wanted = None;
        }
        if rows.is_empty() {
            let missing = (self.unlisted, self.unlisted_bytes);
            if missing.0 > 0 {
                log::error!("Spool: {} events are missing from the file", missing.0);
            }
            self.unlisted = 0;
            self.unlisted_bytes = 0;
            return missing;
        }
        for (seq, size) in rows {
            self.rows.push_back((seq, size));
            self.rows_bytes += size as u64;
            self.through = self.through.max(seq);
            self.unlisted = self.unlisted.saturating_sub(1);
            self.unlisted_bytes = self.unlisted_bytes.saturating_sub(size as u64);
        }
        (0, 0)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Reads the rows `listing` asks for: seq and size only.
pub(super) async fn list_rows(
    pool: &SqlitePool,
    listing: &Listing,
) -> Result<Vec<(i64, usize)>, sqlx::Error> {
    let mut out = Vec::new();
    let (mut after, mut bytes) = (listing.after, 0u64);
    loop {
        let left = listing.max_rows.saturating_sub(out.len());
        let chunk = left.min(LIST_CHUNK);
        if chunk == 0 {
            break;
        }
        let rows = sqlx::query("SELECT seq, size FROM events WHERE seq > $1 ORDER BY seq LIMIT $2")
            .bind(after)
            .bind(i64::try_from(chunk).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await?;
        let done = rows.len() < chunk;
        for row in rows {
            let seq: i64 = row.get("seq");
            let size = usize::try_from(row.get::<i64, _>("size")).unwrap_or(usize::MAX);
            out.push((seq, size));
            after = seq;
            bytes += size as u64;
            if listing.want_bytes.is_some_and(|want| bytes >= want) {
                return Ok(out);
            }
        }
        if done {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_after_an_unlisted_one_are_unlisted_too() {
        let mut index = DiskIndex::default();
        index.written(1, 10, 2);
        index.written(2, 10, 2);
        index.written(3, 10, 2);
        assert_eq!((index.rows.len(), index.unlisted), (2, 1));
        index.pop_front();
        // Room in the list again, but row 4 comes after unlisted row 3.
        index.written(4, 10, 2);
        assert_eq!((index.rows.len(), index.unlisted), (1, 2));
        let listing = index.listing(2, 0.5).expect("at the watermark");
        assert_eq!((listing.after, listing.max_rows), (2, 1));
    }

    #[test]
    fn a_refill_reads_only_the_rows_that_fit() {
        let mut index = DiskIndex::default();
        for (seq, size) in [(1, 10), (2, 10), (3, 100), (4, 10)] {
            index.written(seq, size, 10);
        }
        assert_eq!(index.fitting(10, 25, false), Some((1, 2)));
        assert_eq!(index.fitting(1, 25, false), Some((1, 1)));
        index.drain_front(2);
        // Over the byte room: only with at_least_one.
        assert_eq!(index.fitting(10, 25, false), None);
        assert_eq!(index.fitting(10, 25, true), Some((3, 3)));
    }

    #[test]
    fn listing_more_only_when_the_unlisted_rows_would_make_room() {
        let mut index = DiskIndex::default();
        index.opened(10, 100);
        let fits = |limit: u64| move |_n: u64, freed: u64| freed >= limit;
        assert!(index.unlisted_would_help((0, 0), None, fits(100)));
        assert!(!index.unlisted_would_help((0, 0), None, fits(101)));
        // The eviction limit is used up by what's in memory.
        assert!(!index.unlisted_would_help((3, 30), Some(3), fits(50)));
        index.want(20);
        let listing = index.listing(4, 0.5).expect("asked for");
        assert_eq!(listing.want_bytes, Some(20));
    }
}
