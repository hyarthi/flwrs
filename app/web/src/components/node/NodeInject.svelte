<script lang="ts">
  // A node's Inject tab: send an event into the running scene as if this
  // node emitted it (set values or a Lua script), and the node's saved
  // presets, each sent with one click and optionally repeating while the
  // scene runs. Presets are node settings: changes go to the draft.
  import { untrack } from 'svelte';
  import Send from '@lucide/svelte/icons/send';
  import Save from '@lucide/svelte/icons/save';
  import Trash from '@lucide/svelte/icons/trash-2';
  import Pencil from '@lucide/svelte/icons/pencil';
  import Repeat from '@lucide/svelte/icons/repeat';
  import CodeEditor from '../form/CodeEditor.svelte';
  import Switch from '../Switch.svelte';
  import { ApiError } from '../../lib/api';
  import { samplePayload } from '../../lib/mapping';
  import { injectScope } from '../../lib/lua/scope';
  import {
    describeRepeat,
    getNodeSchemas,
    injectEvent,
    updateDraftNode,
    type GraphNode,
    type InjectPreset,
    type InjectReport,
    type InjectRepeat,
    type SchemaField,
  } from '../../lib/sceneView';

  let {
    readonly,
    sceneId,
    node,
    presets,
    livePresets,
    running,
    onsaved,
  }: {
    /** Events can be sent, but presets not saved (a managed scene's node). */
    readonly: boolean;
    sceneId: string;
    /** The node as last saved (its config is what a preset save sends back). */
    node: GraphNode;
    /** Its presets now (the draft's, or live's). */
    presets: InjectPreset[];
    /** Live's presets: the running scene sends those by name. */
    livePresets: InjectPreset[];
    /** The scene runs this node: events can be sent. */
    running: boolean;
    onsaved: (saved: GraphNode) => void;
  } = $props();

  // ---- the node's out schema: the sample payload and the script's types ----

  let outSchema = $state<SchemaField[] | null>(null);
  $effect(() => {
    const { plugin_id, config } = node;
    untrack(() => {
      getNodeSchemas(plugin_id, config.launch_args)
        .then((s) => {
          outSchema = s.out;
          if (!valuesText) valuesText = JSON.stringify(s.out ? samplePayload(s.out) : {}, null, 2);
        })
        .catch(() => {
          if (!valuesText) valuesText = '{}';
        });
    });
  });
  const scope = $derived(injectScope(outSchema));

  // ---- what to send ----

  let mode = $state<'values' | 'lua'>('values');
  let valuesText = $state('');
  let luaText = $state('-- Return the payload, e.g.:\n-- return { text = "event " .. ctx.count }\nreturn {}');

  type Content = { payload: Record<string, unknown> } | { lua: string };
  function content(): Content | string {
    if (mode === 'lua') return luaText.trim() ? { lua: luaText } : 'The script is empty.';
    try {
      const payload = JSON.parse(valuesText);
      if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return 'The values must be a JSON object.';
      return { payload };
    } catch (e) {
      return `The values aren’t valid JSON: ${e instanceof Error ? e.message : String(e)}`;
    }
  }

  // ---- sending ----

  let sending = $state<string | null>(null); // '' = the editor, else a preset's name
  let result = $state<{ what: string; report: InjectReport } | null>(null);
  let error = $state<ApiError | null>(null);

  async function send(what: string, body: Parameters<typeof injectEvent>[2]) {
    sending = what;
    error = null;
    try {
      result = { what, report: await injectEvent(sceneId, node.id, body) };
    } catch (e) {
      result = null;
      error = e instanceof ApiError ? e : new ApiError(0, String(e));
    } finally {
      sending = null;
    }
  }

  function sendEditor() {
    const c = content();
    if (typeof c === 'string') {
      error = new ApiError(0, c);
      return;
    }
    send('', c);
  }

  const same = (a: InjectPreset, b: InjectPreset) =>
    JSON.stringify([a.payload ?? null, a.lua ?? null]) === JSON.stringify([b.payload ?? null, b.lua ?? null]);

  /** Live's preset by name (its count goes on); one only in the draft, as its content. */
  function sendPreset(p: InjectPreset) {
    const live = livePresets.find((l) => l.name === p.name);
    if (live && same(live, p)) send(p.name, { preset: p.name });
    else send(p.name, p.lua !== undefined ? { lua: p.lua } : { payload: p.payload ?? {} });
  }

  function summary(r: InjectReport): string {
    if (r.targets === 0) return 'The node has no out-edges: nothing received it.';
    const parts = [`${r.queued} queued`];
    if (r.filtered) parts.push(`${r.filtered} filtered out`);
    if (r.duplicates) parts.push(`${r.duplicates} seen before (duplicates)`);
    if (r.dropped) parts.push(`${r.dropped} dropped (queue full)`);
    if (r.mapping_errors) parts.push(`${r.mapping_errors} mapping error${r.mapping_errors === 1 ? '' : 's'}`);
    return `${r.targets} out-edge${r.targets === 1 ? '' : 's'}: ${parts.join(', ')}${r.stored ? '' : '; a durable queue couldn’t store it'}.`;
  }

  // ---- presets: saved to the draft ----

  let name = $state('');
  let repeatKind = $state<'none' | 'every' | 'cron'>('none');
  let everyMs = $state(1000);
  let cron = $state('0 * * * *');
  let timezone = $state('');
  let saving = $state(false);
  let saveError = $state<ApiError | null>(null);

  function repeatOf(): InjectRepeat | undefined {
    if (repeatKind === 'every') return { every_ms: everyMs };
    if (repeatKind === 'cron') return { cron: cron.trim(), ...(timezone.trim() ? { timezone: timezone.trim() } : {}) };
    return undefined;
  }

  async function savePresets(next: InjectPreset[]): Promise<boolean> {
    saving = true;
    saveError = null;
    try {
      const config = { ...node.config };
      if (next.length) config.inject = next;
      else delete config.inject;
      onsaved(await updateDraftNode(sceneId, node.id, { name: node.name, plugin_id: node.plugin_id, config }));
      return true;
    } catch (e) {
      saveError = e instanceof ApiError ? e : new ApiError(0, String(e));
      return false;
    } finally {
      saving = false;
    }
  }

  async function saveAsPreset() {
    const c = content();
    const trimmed = name.trim();
    if (typeof c === 'string' || !trimmed) {
      saveError = new ApiError(0, typeof c === 'string' ? c : 'Give the preset a name.');
      return;
    }
    const preset: InjectPreset = { name: trimmed, ...c };
    const repeat = repeatOf();
    if (repeat) preset.repeat = repeat;
    const index = presets.findIndex((p) => p.name === trimmed);
    const next = index < 0 ? [...presets, preset] : presets.map((p, i) => (i === index ? preset : p));
    if (await savePresets(next)) name = '';
  }

  /** Into the editor, to change it and save it again under its name. */
  function edit(p: InjectPreset) {
    name = p.name;
    if (p.lua !== undefined) {
      mode = 'lua';
      luaText = p.lua;
    } else {
      mode = 'values';
      valuesText = JSON.stringify(p.payload ?? {}, null, 2);
    }
    const r = p.repeat;
    repeatKind = r?.every_ms !== undefined ? 'every' : r?.cron !== undefined ? 'cron' : 'none';
    if (r?.every_ms !== undefined) everyMs = r.every_ms;
    if (r?.cron !== undefined) cron = r.cron;
    timezone = r?.timezone ?? '';
  }

  const toggle = (p: InjectPreset, on: boolean) =>
    savePresets(presets.map((q) => (q.name === p.name && q.repeat ? { ...q, repeat: { ...q.repeat, enabled: on } } : q)));
  const remove = (p: InjectPreset) => savePresets(presets.filter((q) => q.name !== p.name));
</script>

<div class="inject">
  <p class="muted small">
    Send an event into the running scene as if this node emitted it: it’s mapped and routed down the node’s out-edges like
    the plugin’s own events (the plugin itself never sees it).
  </p>
  {#if !running}
    <div class="notice warn" role="status">The scene doesn’t run this node now: enable the scene (or submit the draft) to send events.</div>
  {/if}

  <section class="card editor">
    <div class="row">
      <div class="modes" role="radiogroup" aria-label="What to send">
        <label class="check"><input type="radio" bind:group={mode} value="values" />Set values</label>
        <label class="check"><input type="radio" bind:group={mode} value="lua" />Lua script</label>
      </div>
      {#if mode === 'values' && outSchema}
        <button class="btn ghost" type="button" onclick={() => (valuesText = JSON.stringify(samplePayload(outSchema!), null, 2))}>
          Reset to a sample
        </button>
      {/if}
    </div>
    {#if mode === 'values'}
      <textarea class="input mono" rows="8" spellcheck="false" aria-label="The payload, as JSON" bind:value={valuesText}></textarea>
      <span class="hint muted">The payload as JSON, shaped by the node’s out schema.</span>
    {:else}
      <CodeEditor value={luaText} language="lua" {scope} params={['ctx']} expandable title="Inject script" onchange={(v) => (luaText = v)} />
      <span class="hint muted">
        Runs when sent, as the body of <code>function(ctx)</code>: return the payload as a table. <code>ctx</code> has
        <code>count</code>, <code>time</code> (Unix ms), <code>preset</code>, <code>node_id</code> and <code>scene_id</code>.
      </span>
    {/if}
    <div class="row">
      <button class="btn primary" type="button" disabled={!running || sending !== null} onclick={sendEditor}>
        <Send size={16} strokeWidth={1.75} />{sending === '' ? 'Sending…' : 'Send'}
      </button>
    </div>

    {#if !readonly}
    <details class="save">
      <summary>Save as a preset</summary>
      <div class="save-row">
        <label class="field">Name<input class="input" bind:value={name} maxlength="64" placeholder="e.g. hot reading" /></label>
        <label class="field">
          Repeat
          <select class="input" bind:value={repeatKind}>
            <option value="none">No</option>
            <option value="every">Every …</option>
            <option value="cron">On a cron schedule</option>
          </select>
        </label>
        {#if repeatKind === 'every'}
          <label class="field">Milliseconds<input class="input" type="number" min="100" step="100" bind:value={everyMs} /></label>
        {:else if repeatKind === 'cron'}
          <label class="field">Pattern<input class="input mono" bind:value={cron} placeholder="*/5 * * * *" /></label>
          <label class="field">Time zone<input class="input" bind:value={timezone} placeholder="The server’s" /></label>
        {/if}
        <button class="btn" type="button" disabled={saving} onclick={saveAsPreset}>
          <Save size={16} strokeWidth={1.75} />{presets.some((p) => p.name === name.trim()) ? 'Replace' : 'Save'}
        </button>
      </div>
      <span class="hint muted">Saved with the node, in the draft. A repeating preset sends while the scene runs.</span>
    </details>
    {/if}
  </section>

  {#if error}
    <div class="notice danger" role="alert">
      <div>
        {error.message}
        {#if error.details.length}<ul>{#each error.details as d, i (i)}<li>{d}</li>{/each}</ul>{/if}
      </div>
    </div>
  {/if}
  {#if result}
    <div class="notice ok" role="status">
      <div>
        Sent{result.what ? ` “${result.what}”` : ''}. {summary(result.report)}
        <pre class="mono">{JSON.stringify(result.report.payload, null, 2)}</pre>
      </div>
    </div>
  {/if}

  <section>
    <h3>Presets</h3>
    {#if saveError}
      <div class="notice danger" role="alert">
        <div>
          {saveError.message}
          {#if saveError.details.length}<ul>{#each saveError.details as d, i (i)}<li>{d}</li>{/each}</ul>{/if}
        </div>
      </div>
    {/if}
    {#if presets.length === 0}
      <p class="muted small">None yet. Save what’s in the editor as a preset to send it again with one click.</p>
    {:else}
      <table class="table">
        <thead><tr><th>Name</th><th>Sends</th><th>Repeat</th><th><span class="sr-only">Actions</span></th></tr></thead>
        <tbody>
          {#each presets as p (p.name)}
            <tr>
              <td>{p.name}</td>
              <td class="muted">{p.lua !== undefined ? 'a script' : 'set values'}</td>
              <td>
                {#if p.repeat}
                  <span class="repeat">
                    <Switch checked={p.repeat.enabled !== false} label={`Repeat ${p.name}`} disabled={readonly} busy={saving} onchange={(on) => toggle(p, on)} />
                    <Repeat size={14} strokeWidth={1.75} />{describeRepeat(p.repeat)}
                  </span>
                {:else}
                  <span class="muted">—</span>
                {/if}
              </td>
              <td class="actions">
                <button class="btn ghost icon" type="button" disabled={!running || sending !== null} title="Send it now" aria-label={`Send ${p.name}`} onclick={() => sendPreset(p)}>
                  <Send size={16} strokeWidth={1.75} />
                </button>
                <button class="btn ghost icon" type="button" title="Edit (in the editor above)" aria-label={`Edit ${p.name}`} onclick={() => edit(p)}>
                  <Pencil size={16} strokeWidth={1.75} />
                </button>
                <button class="btn ghost icon" type="button" disabled={readonly || saving} title="Delete (in the draft)" aria-label={`Delete ${p.name}`} onclick={() => remove(p)}>
                  <Trash size={16} strokeWidth={1.75} />
                </button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    {/if}
  </section>
</div>

<style>
  .inject {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }

  .small {
    font-size: var(--text-sm);
  }

  .editor {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-3);
  }

  .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-3);
  }

  .modes {
    display: flex;
    gap: var(--space-4);
  }

  textarea {
    height: auto;
    min-height: 10em;
    resize: vertical;
    font-size: var(--text-sm);
  }

  .hint {
    font-size: var(--text-xs);
  }

  .save summary {
    cursor: pointer;
    font-size: var(--text-sm);
  }

  .save-row {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: var(--space-2);
    margin: var(--space-2) 0 var(--space-1);
  }

  pre {
    margin: var(--space-2) 0 0;
    font-size: var(--text-xs);
    white-space: pre-wrap;
  }

  h3 {
    margin: 0 0 var(--space-2);
    font-size: var(--text-sm);
  }

  .repeat {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    font-size: var(--text-sm);
  }

  .actions {
    text-align: right;
    white-space: nowrap;
  }

  ul {
    margin: var(--space-1) 0 0;
    padding-left: var(--space-4);
  }
</style>
