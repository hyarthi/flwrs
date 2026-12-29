<script lang="ts">
  // The scene's settings (name, hop limit, node defaults, groups), edited in the
  // draft like the graph: they reach live when the draft is submitted.
  import { untrack } from 'svelte';
  import Modal from '../Modal.svelte';
  import { ApiError } from '../../lib/api';
  import { updateDraftNode, updateDraftSettings, type SceneView } from '../../lib/sceneView';
  import { groupEdit, groupsOf, isEditable, membersByGroup, movedMembership, rowProblems, toRows, withGroups } from '../../lib/groups';
  import GroupEditor from './GroupEditor.svelte';
  import { getInfo, type ServerInfo } from '../../lib/server';
  import { cluster } from '../../lib/cluster.svelte';
  import { tagProblems } from '../../lib/placement';
  import { DEFAULT_SLOTS, fromPartitioningForm, modeLabel, readReplicas, toPartitioningForm, toReplicaForm } from '../../lib/slots';
  import ModeMark from './ModeMark.svelte';
  import { ROLES, fits, pickStore, type StoreRole } from '../../lib/queueStores';

  let { view, onclose }: { view: SceneView; onclose: () => void } = $props();

  // The form starts from the settings as they are when it opens.
  const current = untrack(() => view.draft?.settings ?? view.scene);
  let name = $state(current.name);
  let maxHops = $state<number | null | undefined>(current.max_hops);
  let durable = $state(current.defaults.durable ?? false);
  let queueStore = $state(current.defaults.queue_store ?? '');
  /** The store per kind of queue ('' = the umbrella above). */
  let roleStores = $state<Record<StoreRole, string>>({
    spill: current.defaults.spill_queue_store ?? '',
    durable: current.defaults.durable_queue_store ?? '',
    cool: current.defaults.cool_queue_store ?? '',
  });
  let remoteAuth = $state<'' | 'token' | 'mtls'>(current.defaults.remote_auth ?? '');
  /** '' = the server's default (TLS required when the hub has a TLS listener). */
  let requireTls = $state<'' | 'true' | 'false'>(current.defaults.require_tls === undefined ? '' : String(current.defaults.require_tls) as 'true' | 'false');
  let allowLossy = $state(current.defaults.allow_lossy_moves ?? false);
  let drainTimeout = $state(current.defaults.drain_timeout ?? '');
  /** A share from 0 to 1, as text ('' = the server's sample_rate). */
  let traceRate = $state(current.defaults.trace_sample_rate === undefined ? '' : String(current.defaults.trace_sample_rate));
  const traceRateValue = $derived(traceRate.trim() ? Number(traceRate) : undefined);
  const traceRateBad = $derived(traceRateValue !== undefined && !(traceRateValue >= 0 && traceRateValue <= 1));
  let tags = $state((current.defaults.tags ?? []).join(', '));
  const tagCheck = $derived(tagProblems(tags));
  let mode = $state(current.defaults.mode ?? 'hot');
  let replicas = $state(toReplicaForm(current.defaults.replicas));
  const replicaCheck = $derived(readReplicas(replicas));
  let partitioning = $state(toPartitioningForm(current.defaults.partitioning));
  const partitionCheck = $derived(fromPartitioningForm(partitioning));

  // Groups: edited as rows; members follow a rename or a delete on save.
  const graph = untrack(() => view.draft?.nodes ?? view.nodes);
  const beforeGroups = current.groups ?? [];
  const groupMembers = membersByGroup(graph);
  const checkProblems = untrack(() => (view.draft_check ?? view.check).problems);
  let groupRows = $state(toRows(beforeGroups));
  const edit = $derived(groupEdit(beforeGroups, groupRows));
  const groupsInvalid = $derived(rowProblems(groupRows).size > 0);
  /** The server refuses a groups list holding a family it doesn't accept. */
  const blockedBy = $derived(edit.changed ? edit.groups.filter((g) => !isEditable(g)).map((g) => g.id) : []);

  // The server's own defaults, to say what leaving a setting out means.
  let info = $state<ServerInfo | null>(null);
  getInfo()
    .then((i) => (info = i))
    .catch(() => {});

  let busy = $state(false);
  let error = $state<ApiError | null>(null);

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    error = null;
    try {
      const undo = edit.changed ? { group: `groups-${Date.now()}-${Math.random().toString(36).slice(2)}`, label: 'Edit groups' } : undefined;
      await updateDraftSettings(view.scene.id, {
        name: name.trim(),
        max_hops: typeof maxHops === 'number' ? maxHops : null,
        defaults: {
          // What the form doesn't edit is kept as it is.
          ...Object.fromEntries(
            Object.entries(current.defaults).filter(
              ([k]) =>
                !['durable', 'queue_store', 'spill_queue_store', 'durable_queue_store', 'cool_queue_store', 'remote_auth', 'require_tls', 'allow_lossy_moves', 'drain_timeout', 'tags', 'trace_sample_rate'].includes(k) &&
                // Cluster settings are edited only in cluster mode.
                !(cluster.instanceId && ['partitioning', 'mode', 'replicas'].includes(k)),
            ),
          ),
          ...(cluster.instanceId && mode === 'hot' && partitionCheck.value ? { partitioning: partitionCheck.value } : {}),
          ...(cluster.instanceId && mode === 'cool' ? { mode } : {}),
          ...(cluster.instanceId && mode === 'cool' && replicaCheck.value
            ? { replicas: replicaCheck.value }
            : {}),
          ...(allowLossy ? { allow_lossy_moves: true } : {}),
          ...(tagCheck.tags.length ? { tags: tagCheck.tags } : {}),
          ...(drainTimeout.trim() ? { drain_timeout: drainTimeout.trim() } : {}),
          ...(traceRateValue !== undefined ? { trace_sample_rate: traceRateValue } : {}),
          ...(durable ? { durable } : {}),
          ...(queueStore ? { queue_store: queueStore } : {}),
          ...Object.fromEntries(
            ROLES.filter(({ role }) => roleStores[role]).map(({ role }) => [`${role}_queue_store`, roleStores[role]]),
          ),
          ...(remoteAuth ? { remote_auth: remoteAuth } : {}),
          ...(requireTls ? { require_tls: requireTls === 'true' } : {}),
        },
        ...(edit.changed ? { groups: edit.groups } : {}),
      }, undo);
      // Members follow renames and deletes (nodes removed in the draft can't be edited).
      for (const n of view.draft?.nodes ?? view.nodes) {
        if ('change' in n && n.change === 'removed') continue;
        const next = movedMembership(groupsOf(n.config), edit.moves);
        if (next) await updateDraftNode(view.scene.id, n.id, { name: n.name, plugin_id: n.plugin_id, config: withGroups(n.config, next) }, undo);
      }
      onclose();
    } catch (e) {
      error = e instanceof ApiError ? e : new ApiError(0, String(e));
    } finally {
      busy = false;
    }
  }
</script>

<Modal title="Scene settings" {onclose} size="sm">
  <form onsubmit={submit}>
    <fieldset class="plain" disabled={!!view.scene.managed_by}>
    <label class="field">
      Name
      <input class="input" bind:value={name} maxlength="200" required />
    </label>
    <label class="field">
      Hop limit
      <input class="input" type="number" min="1" max="10000" step="1" placeholder={info ? `Default (${info.max_hops})` : 'Default'} bind:value={maxHops} />
      <span class="hint">Events are dropped after this many handovers (stops runaway loops). Empty = the server’s default (<code>[director] max_hops</code>).</span>
    </label>
    {#if cluster.instanceId}
      <fieldset>
        <legend>In the cluster</legend>
        <div class="modes" role="radiogroup" aria-label="How the scene runs">
          {#each ['hot', 'cool'] as const as m (m)}
            <label class="mode" title={modeLabel(m)}>
              <input type="radio" name="mode" value={m} bind:group={mode} /><ModeMark mode={m} /><span>{m === 'cool' ? 'Cool' : 'Hot'}</span>
            </label>
          {/each}
        </div>
        <span class="hint">{modeLabel(mode)}.</span>
        {#if mode === 'cool'}
          <div class="row">
            <label class="field" title="How many replicas of each node run at least, at most one per instance; a node may set its own.">
              Replicas per node
              <input class="input" inputmode="numeric" bind:value={replicas.min} placeholder="Default (1)" />
            </label>
            <label class="field" title="Above the least: replicas are added while a node's backlog per replica is over its target, and taken away once it has stayed low ([cluster.autoscale]).">
              At most
              <input class="input" inputmode="numeric" bind:value={replicas.max} placeholder="Default (no scaling)" />
            </label>
            <label class="field" title="Events waiting per replica a scaling node aims at.">
              Target backlog
              <input class="input" inputmode="numeric" bind:value={replicas.target} placeholder="Default (the server’s)" />
            </label>
          </div>
          {#each replicaCheck.problems as p, i (i)}<span class="hint error">{p}</span>{/each}
        {:else}
        <label class="check" title="The scene's events are hashed into slots on a key, and its slots spread over several instances, each running every node for its slots.">
          <input type="checkbox" bind:checked={partitioning.enabled} />Partitioned <span class="muted">(default: off: one slot on one instance)</span>
        </label>
        {#if partitioning.enabled}
          <div class="row">
            <label class="field" title="How many slots its events are hashed into. Changing it starts the slots' state over.">
              Slots
              <input class="input" inputmode="numeric" bind:value={partitioning.slots} placeholder={`Default (${DEFAULT_SLOTS})`} />
            </label>
            <label class="field" title="It waits until this many instances can run it.">
              Hosts, at least
              <input class="input" inputmode="numeric" bind:value={partitioning.min} placeholder="Default (1)" />
            </label>
            <label class="field" title="It runs on at most this many instances at once.">
              Hosts, at most
              <input class="input" inputmode="numeric" bind:value={partitioning.max} placeholder="Default (at least)" />
            </label>
          </div>
          {#each partitionCheck.problems as p, i (i)}<span class="hint error">{p}</span>{/each}
        {/if}
        {/if}
      </fieldset>
    {/if}
    <fieldset>
      <legend>Defaults for the scene’s nodes</legend>
      <label class="check"><input type="checkbox" bind:checked={durable} />Durable queues (events survive a restart) <span class="muted">(default: off)</span></label>
      {#if cluster.instanceId}
        <label class="check" title="A move to another instance would lose what nodes keep in their folders (their state set to local). Failover and drains move the scene whatever this says.">
          <input type="checkbox" bind:checked={allowLossy} />Rebalancing may move the scene even when nodes would lose their local state <span class="muted">(default: off)</span>
        </label>
        <label class="field" title="Names other scenes' placement groups refer to (keep away from, beside, spread among).">
          Tags
          <input class="input" bind:value={tags} placeholder="e.g. db, ha-a" />
          {#each tagCheck.problems as p, i (i)}<span class="hint error">{p}</span>{/each}
        </label>
        <label class="field" title="When the scene moves to another instance, its sources stop and what's in its memory and spill queues is delivered first, for at most this long; then it moves on and what's left is lost.">
          Longest wait for its queues to empty before a move
          <input class="input" bind:value={drainTimeout} placeholder="The cluster's drain_timeout (e.g. 30s, 5m)" />
        </label>
      {/if}
      <label class="field" title="Where the server exports traces ([telemetry.traces]): how many of the traces starting in this scene are recorded. 0 records none, not even those a caller asks for.">
        Share of traces recorded (0 to 1)
        <input class="input" inputmode="decimal" bind:value={traceRate} placeholder="The server’s sample_rate" />
        {#if traceRateBad}<span class="hint error">A number from 0 to 1.</span>{/if}
      </label>
      <label class="field">
        Node queues keep their events in
        <select class="input" bind:value={queueStore}>
          <option value="">The server’s default{info ? ` (${info.queue_store})` : ''}</option>
          {#each info?.stores ?? [] as store (store.name)}
            <option value={store.name}>{store.name} ({store.backend})</option>
          {/each}
          {#if queueStore && info && !info.stores.some((s) => s.name === queueStore)}
            <option value={queueStore}>{queueStore} (not on this server)</option>
          {/if}
        </select>
        <span class="hint">Unless a store is set below for their kind of queue (here or at the server).</span>
      </label>
      {#each ROLES.filter(({ role }) => role !== 'cool' || cluster.instanceId) as r (r.role)}
        {@const fallback = info
          ? pickStore(r.role, {}, { any: queueStore || null }, { any: info.queue_store, [r.role]: info[`${r.role}_queue_store`] })
          : ''}
        <label class="field" title={r.hint}>
          {r.label}
          <select class="input" bind:value={roleStores[r.role]}>
            <option value="">The default{fallback ? ` (${fallback})` : ''}</option>
            {#each (info?.stores ?? []).filter((s) => fits(r.role, s.backend)) as store (store.name)}
              <option value={store.name}>{store.name} ({store.backend})</option>
            {/each}
            {#if roleStores[r.role] && info && !info.stores.some((s) => s.name === roleStores[r.role])}
              <option value={roleStores[r.role]}>{roleStores[r.role]} (not on this server)</option>
            {/if}
          </select>
        </label>
      {/each}
      <label class="field">
        Remote nodes authenticate with
        <select class="input" bind:value={remoteAuth}>
          <option value="">The server’s default (token)</option>
          <option value="token">A pre-shared token</option>
          <option value="mtls">A TLS client certificate (mTLS)</option>
        </select>
      </label>
      <label class="field">
        Remote nodes with a token must connect over TLS
        <select class="input" bind:value={requireTls}>
          <option value="">The server’s default{info ? (info.hub_tls_address ? ' (yes)' : ' (no)') : ''}</option>
          <option value="true">Yes</option>
          <option value="false">No (plain TCP allowed)</option>
        </select>
        <span class="hint">The server requires TLS when its hub has a TLS listener (<code>[hub.tls]</code>){info ? (info.hub_tls_address ? ': it has one.' : ': it has none.') : '.'}</span>
      </label>
      <span class="hint muted">A node’s own setting wins over these.</span>
    </fieldset>
    <GroupEditor bind:rows={groupRows} members={groupMembers} problems={checkProblems} />
    {#if blockedBy.length}
      <div class="notice warn" role="status">A scene doesn’t accept {blockedBy.join(', ')}: delete {blockedBy.length === 1 ? 'it' : 'them'} to save changes to groups.</div>
    {/if}
    {#if error}
      <div class="notice danger" role="alert">
        <div>
          {error.message}
          {#if error.details.length}
            <ul>{#each error.details as detail, i (i)}<li>{detail}</li>{/each}</ul>
          {/if}
        </div>
      </div>
    {/if}
    </fieldset>
    <p class="muted hint">{view.scene.managed_by ? `Changed only by ${view.scene.managed_by}.` : 'Saved to the draft: live changes when you submit it.'}</p>
    <div class="dialog-actions">
      <button class="btn" type="button" onclick={onclose}>{view.scene.managed_by ? 'Close' : 'Cancel'}</button>
      {#if !view.scene.managed_by}
      <button class="btn primary" type="submit" disabled={busy || !name.trim() || groupsInvalid || blockedBy.length > 0 || traceRateBad || tagCheck.problems.length > 0 || (mode === 'hot' && partitionCheck.problems.length > 0) || (mode === 'cool' && replicaCheck.problems.length > 0)}>Save to draft</button>
      {/if}
    </div>
  </form>
</Modal>

<style>
  .modes {
    display: flex;
    gap: var(--space-4);
  }
  .mode {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    cursor: pointer;
  }
  .row {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: var(--space-2);
  }
  form,
  fieldset {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }

  fieldset {
    margin: 0;
    padding: var(--space-3);
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  legend {
    padding: 0 var(--space-1);
    font-size: var(--text-sm);
    font-weight: 500;
  }

  .hint {
    font-size: var(--text-xs);
  }

  .error {
    color: var(--danger);
  }

  ul {
    margin: var(--space-1) 0 0;
    padding-left: var(--space-4);
  }
</style>
