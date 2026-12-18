// A list the server pages, its search and page kept together: a new search
// starts at page 1.

import { pageInfo, type PageInfo } from './paging';

/** A page size that means "as many rows as fit on screen" (`fitRows`). */
export const AUTO = 0;

/**
 * A list the server pages: its search (sent once typing pauses), page and
 * page size (remembered under `key`), as `offset` / `limit` / `q`
 * parameters; `answered` takes the total the server counted.
 *
 * With `fit`, the page size follows the room the list has on screen
 * (`fitRows` measures it and calls `fit`); a list offering sizes offers
 * that as [`AUTO`] among them, its default.
 */
export class RemotePaging {
  #query = $state('');
  /** The search as sent: `query` once typing paused. */
  #sent = $state('');
  #timer: ReturnType<typeof setTimeout> | undefined;
  page = $state(0);
  #size = $state(20);
  /** The size follows the room on screen. */
  #auto = $state(false);
  /** Rows matching the search, as the server last counted them. */
  total = $state(0);
  readonly sizes: number[];
  private readonly key?: string;

  constructor(size: number, options: { sizes?: number[]; key?: string; fit?: boolean } = {}) {
    this.key = options.key;
    const fit = options.fit ?? false;
    const sizes = options.sizes ?? [size];
    this.sizes = fit && sizes.length > 1 ? [AUTO, ...sizes] : sizes;
    let kept = NaN;
    try {
      const stored = options.key ? localStorage.getItem(options.key) : null;
      kept = stored === null ? NaN : Number(stored);
    } catch {
      // storage unavailable
    }
    if (fit && (Number.isNaN(kept) || kept === AUTO)) {
      this.#auto = true;
      this.#size = size;
    } else {
      this.#size = sizes.includes(kept) ? kept : size;
    }
  }

  /** The size follows the room on screen. */
  get auto() {
    return this.#auto;
  }

  /** The size as picked: [`AUTO`] or a number of rows. */
  get choice() {
    return this.#auto ? AUTO : this.#size;
  }

  get query() {
    return this.#query;
  }

  set query(value: string) {
    this.#query = value;
    clearTimeout(this.#timer);
    this.#timer = setTimeout(() => {
      this.#sent = value.trim();
      this.page = 0;
    }, 250);
  }

  get size() {
    return this.#size;
  }

  /**
   * Another page size, or [`AUTO`] (remembered): the page holding the first
   * row shown so far.
   */
  set size(value: number) {
    this.#auto = value === AUTO;
    if (value !== AUTO) this.#resize(value);
    try {
      if (this.key) localStorage.setItem(this.key, String(value));
    } catch {
      // not remembered
    }
  }

  /** The rows that fit on screen, for a size that follows it (else nothing). */
  fit(rows: number) {
    if (this.#auto && rows !== this.#size) this.#resize(rows);
  }

  #resize(size: number) {
    const offset = this.offset;
    this.#size = size;
    this.page = Math.floor(offset / size);
  }

  get offset() {
    return this.page * this.#size;
  }

  /** `offset=…&limit=…[&q=…]`. */
  get params(): string {
    const p = new URLSearchParams({ offset: String(this.offset), limit: String(this.#size) });
    if (this.#sent) p.set('q', this.#sent);
    return p.toString();
  }

  /** The server's count; a page past the end (rows went away) moves back to the last one. */
  answered(total: number) {
    this.total = total;
    const last = Math.max(0, Math.ceil(total / this.#size) - 1);
    if (this.page > last) this.page = last;
  }

  /** The pager's view, `shown` rows on the page. */
  info(shown: number): PageInfo {
    return pageInfo(this.offset, this.#size, this.total, shown);
  }
}
