<script lang="ts">
  // The scene's Events panel, under the canvas: events from every node that
  // runs with an event log (debug sinks), merged, live. Its height is
  // dragged at the top edge and kept in `localStorage` (`flwrs.eventsPanel`).
  import X from '@lucide/svelte/icons/x';
  import EventsView from '../events/EventsView.svelte';

  let {
    sceneId,
    nodes,
    nameOf,
    onclose,
  }: {
    sceneId: string;
    /** The nodes running with an event log now. */
    nodes: { id: string; name: string; text_search: boolean }[];
    nameOf: (id: string) => string;
    onclose: () => void;
  } = $props();

  const KEY = 'flwrs.eventsPanel';
  let height = $state(Number(localStorage.getItem(KEY)) || 280);

  function resize(e: PointerEvent) {
    const start = e.clientY;
    const from = height;
    const target = e.currentTarget as HTMLElement;
    target.setPointerCapture(e.pointerId);
    const move = (m: PointerEvent) => (height = Math.min(Math.max(from + start - m.clientY, 140), window.innerHeight * 0.8));
    const up = () => {
      target.removeEventListener('pointermove', move);
      localStorage.setItem(KEY, String(Math.round(height)));
    };
    target.addEventListener('pointermove', move);
    target.addEventListener('pointerup', up, { once: true });
  }
</script>

<section class="panel" style:height={`${height}px`} aria-label="Events">
  <div class="grip" role="separator" aria-orientation="horizontal" aria-label="Resize the events panel" onpointerdown={resize}></div>
  <header>
    <h3>Events</h3>
    <span class="muted small">
      {nodes.length ? nodes.map((n) => n.name).join(', ') : 'No node runs with an event log (add a Debug sink, or start the scene).'}
    </span>
    <button class="btn ghost icon" type="button" aria-label="Close the events panel" title="Close" onclick={onclose}>
      <X size={16} strokeWidth={1.75} />
    </button>
  </header>
  <div class="body">
    <EventsView {sceneId} nodes={nodes.map((n) => ({ id: n.id, name: n.name }))} {nameOf} textSearch={nodes.some((n) => n.text_search)} />
  </div>
</section>

<style>
  .panel {
    position: relative;
    display: flex;
    flex-direction: column;
    flex: none;
    border-top: 1px solid var(--border);
    background: var(--surface);
  }

  .grip {
    position: absolute;
    top: -4px;
    left: 0;
    right: 0;
    height: 8px;
    cursor: ns-resize;
    z-index: 1;
  }

  header {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-1) var(--space-2) 0 var(--space-3);
  }

  header span {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  h3 {
    margin: 0;
    font-size: var(--text-sm);
  }

  .body {
    flex: 1;
    min-height: 0;
    display: flex;
    padding: var(--space-2) var(--space-3) var(--space-3);
  }
</style>
