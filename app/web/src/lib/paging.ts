// Lists in the UI: the server pages and searches them; these say where a
// page sits.

/** What a paged list answers: its rows under their own key, and where they sit. */
export interface Paged {
  /** How many rows match the search in all. */
  total: number;
  offset: number;
  limit: number;
}

/** `ids=a,b,…` asks for those rows by id (at most `MAX_IDS` a call). */
export const MAX_IDS = 200;

/** `ids` in calls of at most `MAX_IDS`. */
export function idBatches(ids: string[]): string[][] {
  const out: string[][] = [];
  for (let i = 0; i < ids.length; i += MAX_IDS) out.push(ids.slice(i, i + MAX_IDS));
  return out;
}

/** Where a page sits in its list (what the pager shows). */
export interface PageInfo {
  /** The page shown (0-based), clamped to the last one. */
  page: number;
  pages: number;
  /** Rows after the search. */
  total: number;
  /** Index of the first row shown in `total` (0-based). */
  first: number;
  /** Rows on this page. */
  shown: number;
}

/** The page holding row `offset` of `total`, `size` rows a page (a server's answer). */
export function pageInfo(offset: number, size: number, total: number, shown: number): PageInfo {
  const pages = Math.max(1, Math.ceil(total / size));
  const page = Math.min(Math.floor(offset / size), pages - 1);
  return { page, pages, total, first: page * size, shown };
}
