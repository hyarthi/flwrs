<script lang="ts">
  import { flushSync } from 'svelte';

  // Every tooltip in the app: an element with a `title` (or `data-tooltip`)
  // shows it in our tooltip instead of the browser's, as the browser would
  // (the nearest one around the pointer); a button or link showing only an
  // icon names itself from its `aria-label` too. On hover after a short
  // rest, and at once on keyboard focus (the focused element's own). One
  // instance for the whole app (App.svelte), so nothing needs more than its
  // attribute. The `title` is held back while the pointer is on it, so the
  // browser's never shows. `data-tooltip=""` (or `title=""`) means none here.
  // `data-tooltip-side="right"`: beside the element (the collapsed
  // sidebar). A popover, so it's drawn above modal dialogs too.

  /** How long the pointer rests on an element before its tooltip shows. */
  const DELAY_MS = 350;
  /** Room kept from the element and the window's edges, in px. */
  const GAP = 6;

  let el: HTMLDivElement;
  let text = $state('');
  let side = $state<'above' | 'below' | 'right'>('above');
  let x = $state(0);
  let y = $state(0);

  /** The element shown (or about to be), and the `title` held back from it. */
  let current: Element | null = null;
  let heldTitle: string | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let shown = false;

  const CONTROLS = 'button, a[href], [role="button"], summary';

  /** What `node` says about itself: a tooltip, explicitly none, or nothing. */
  function own(node: Element): string | null | undefined {
    const tip = node.getAttribute('data-tooltip') ?? node.getAttribute('title');
    if (tip !== null) return tip.trim() || null;
    if (node instanceof HTMLElement && node.matches(CONTROLS) && node.innerText.trim() === '') {
      return node.getAttribute('aria-label')?.trim() || undefined;
    }
    return undefined;
  }

  /** The element whose tooltip applies at `node`: the nearest that has one. */
  function tipAt(node: EventTarget | null, nearest: boolean): { target: Element; label: string } | null {
    let at = node instanceof Element ? node : null;
    while (at && at !== el) {
      const label = own(at);
      if (label === null) return null;
      if (label !== undefined) return { target: at, label };
      if (!nearest) return null;
      at = at.parentElement;
    }
    return null;
  }

  // The app may set the held `title` again (a reactive value): taken as
  // the new text, and held back again.
  const watcher = new MutationObserver(() => {
    if (!current) return;
    const title = current.getAttribute('title');
    if (title === null) return;
    heldTitle = title;
    current.removeAttribute('title');
    if (shown && !current.hasAttribute('data-tooltip')) {
      if (title.trim()) text = title.trim();
      else hide();
    }
  });

  function hold(target: Element) {
    const title = target.getAttribute('title');
    if (title !== null) {
      heldTitle = title;
      target.removeAttribute('title');
    }
    watcher.observe(target, { attributes: true, attributeFilter: ['title'] });
  }

  function hide() {
    clearTimeout(timer);
    watcher.disconnect();
    if (current && heldTitle !== null && !current.hasAttribute('title')) {
      current.setAttribute('title', heldTitle);
    }
    current = null;
    heldTitle = null;
    shown = false;
    if (el?.matches(':popover-open')) el.hidePopover();
  }

  function show(target: Element, label: string) {
    if (!target.isConnected || current !== target) return;
    // The text in place first, so it's measured as it'll show.
    flushSync(() => (text = label));
    shown = true;
    // Shown again each time: the newest popover is drawn on top (above an
    // open dialog that came after the last one).
    if (el.matches(':popover-open')) el.hidePopover();
    el.showPopover();
    place(target);
  }

  /** Above the element, centred (below when there's no room); or beside it. */
  function place(target: Element) {
    const r = target.getBoundingClientRect();
    const tip = el.getBoundingClientRect();
    if (target.getAttribute('data-tooltip-side') === 'right') {
      side = 'right';
      x = Math.round(r.right + GAP);
      y = Math.round(Math.min(Math.max(r.top + r.height / 2 - tip.height / 2, GAP), window.innerHeight - tip.height - GAP));
      return;
    }
    side = r.top - tip.height - GAP < GAP ? 'below' : 'above';
    const top = side === 'below' ? r.bottom + GAP : r.top - tip.height - GAP;
    const left = r.left + r.width / 2 - tip.width / 2;
    x = Math.round(Math.min(Math.max(left, GAP), window.innerWidth - tip.width - GAP));
    y = Math.round(top);
  }

  function enter(node: EventTarget | null, nearest: boolean, delay: number) {
    const found = tipAt(node, nearest);
    if (found?.target === current) return;
    hide();
    if (!found) return;
    current = found.target;
    hold(found.target);
    timer = setTimeout(() => show(found.target, found.label), delay);
  }

  function onpointerover(e: PointerEvent) {
    if (e.pointerType === 'touch') return;
    enter(e.target, true, DELAY_MS);
  }

  function onpointerout(e: PointerEvent) {
    if (!current) return;
    // Still within the element (moving between its parts).
    if (e.relatedTarget instanceof Node && current.contains(e.relatedTarget)) return;
    hide();
  }

  function onfocusin(e: FocusEvent) {
    if (e.target instanceof Element && e.target.matches(':focus-visible')) enter(e.target, false, 0);
  }

  function onfocusout(e: FocusEvent) {
    if (current && e.target === current) hide();
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.key === 'Escape') hide();
  }
</script>

<svelte:document
  {onpointerover}
  {onpointerout}
  {onfocusin}
  {onfocusout}
  onpointerdown={hide}
  {onkeydown}
  onscrollcapture={hide}
/>
<svelte:window onblur={hide} onresize={hide} />

<div bind:this={el} class="tooltip" class:below={side === 'below'} class:right={side === 'right'} popover="manual" role="tooltip" style:left="{x}px" style:top="{y}px">
  {text}
</div>

<style>
  .tooltip {
    /* The popover's own placement and frame, replaced. */
    position: fixed;
    inset: auto;
    margin: 0;
    border: 0;
    overflow: visible;
    max-width: 20rem;
    padding: var(--space-1) var(--space-2);
    border-radius: var(--radius-sm);
    background: var(--text);
    color: var(--surface);
    font-size: var(--text-xs);
    font-weight: 500;
    line-height: 1.4;
    white-space: pre-line;
    pointer-events: none;
    box-shadow: var(--shadow);
    animation: appear var(--dur-fast) var(--ease);
  }

  @keyframes appear {
    from {
      opacity: 0;
      transform: translateY(2px);
    }
  }

  .tooltip.below {
    animation-name: appear-below;
  }

  @keyframes appear-below {
    from {
      opacity: 0;
      transform: translateY(-2px);
    }
  }

  .tooltip.right {
    animation-name: appear-right;
  }

  @keyframes appear-right {
    from {
      opacity: 0;
      transform: translateX(-2px);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .tooltip {
      animation: none;
    }
  }
</style>
