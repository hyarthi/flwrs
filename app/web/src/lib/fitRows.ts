// A paged list's size from the room it has on screen: as many rows as fit
// between the top of its rows (a table's body, or a list) and the bottom of
// the page's scrolling area (less its pager), or, for a list further down
// the page, as many as a screenful holds. Measured from the rows it renders; again when the window
// or the page's area changes size.

import type { RemotePaging } from './paging.svelte';

/** Fewer rows than this aren't worth a page: a screenful instead. */
const MIN_ROWS = 5;
/** What the server answers at most (`paging::MAX_LIMIT`). */
const MAX_ROWS = 200;
/** Below the rows: the pager and the page's bottom padding (px). */
const BELOW = 72;
/** Resizes come in bursts: one measure after they settle (ms). */
const SETTLE_MS = 150;

export interface FitRows {
  paging: RemotePaging;
  /** A row's height before any is rendered (px). */
  row?: number;
}

/** The nearest ancestor that scrolls (the app's content area). */
function scroller(node: HTMLElement): HTMLElement {
  for (let el = node.parentElement; el; el = el.parentElement) {
    const { overflowY } = getComputedStyle(el);
    if (overflowY === 'auto' || overflowY === 'scroll') return el;
  }
  return document.documentElement;
}

/** How many rows of `row` px fit below `bodyTop` (after a `head`), inside `area`. */
export function rowsThatFit(area: { top: number; height: number }, bodyTop: number, head: number, row: number): number {
  let room = area.top + area.height - bodyTop - BELOW;
  // Too far down the page: a screenful, for when it's scrolled to.
  if (room < MIN_ROWS * row) room = area.height - head - BELOW;
  return Math.min(MAX_ROWS, Math.max(MIN_ROWS, Math.floor(room / row)));
}

/** `use:fitRows={{ paging }}` on the element holding the list's `<table>` (or `<ul>` / `<ol>`). */
export function fitRows(node: HTMLElement, options: FitRows) {
  let { paging, row: estimate = 44 } = options;
  const area = scroller(node);
  /** A rendered row's height, once there is one (rows don't change it after). */
  let measured: number | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;

  function measure() {
    const body = node.querySelector('tbody, ul, ol');
    if (!body) return;
    const first = body.firstElementChild;
    if (measured === null && first && body.children.length > 1) {
      measured = first.getBoundingClientRect().height || null;
    }
    const box = area.getBoundingClientRect();
    // The body's top in the page, as if scrolled to the top: the same
    // answer wherever the page is scrolled.
    const bodyTop = body.getBoundingClientRect().top + area.scrollTop;
    const head = node.querySelector('thead')?.getBoundingClientRect().height ?? 0;
    const top = area === document.documentElement ? 0 : box.top;
    const height = area === document.documentElement ? window.innerHeight : area.clientHeight;
    paging.fit(rowsThatFit({ top, height }, bodyTop, head, measured ?? estimate));
  }

  function later() {
    clearTimeout(timer);
    timer = setTimeout(measure, SETTLE_MS);
  }

  // The first rows tell a row's height: measured once they're there.
  const rows = new MutationObserver(() => {
    if (measured === null) measure();
  });
  rows.observe(node, { childList: true, subtree: true });
  const resized = new ResizeObserver(later);
  resized.observe(area);
  measure();

  return {
    update(next: FitRows) {
      paging = next.paging;
      estimate = next.row ?? estimate;
      measure();
    },
    destroy() {
      clearTimeout(timer);
      rows.disconnect();
      resized.disconnect();
    },
  };
}
