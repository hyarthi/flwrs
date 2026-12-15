<script lang="ts">
  // The server page's Capabilities tab: what this machine offers (detected,
  // declared in [capabilities], found by probes), each value's source, every
  // probe's last run, and the probes uploaded through the API.
  import RotateCw from '@lucide/svelte/icons/rotate-cw';
  import Upload from '@lucide/svelte/icons/upload';
  import Download from '@lucide/svelte/icons/download';
  import Trash from '@lucide/svelte/icons/trash-2';
  import Modal from '../Modal.svelte';
  import ConfirmDialog from '../ConfirmDialog.svelte';
  import TokenPrompt from '../plugins/TokenPrompt.svelte';
  import { ApiError } from '../../lib/api';
  import { formatBytes } from '../node/uploads';
  import {
    deleteProbe,
    getCapabilities,
    getProbeSettings,
    listProbes,
    probeContentUrl,
    probeName,
    runProbes,
    uploadProbe,
    type Probe,
    type ProbeSettings,
    type Report,
  } from '../../lib/capabilities';

  let report = $state<Report | null>(null);
  let settings = $state<ProbeSettings | null>(null);
  let uploads = $state<Probe[]>([]);
  let error = $state<string | null>(null);
  let running = $state(false);

  const text = (e: unknown) => (e instanceof ApiError ? e.message : String(e));

  async function load() {
    try {
      [report, settings, uploads] = await Promise.all([getCapabilities(), getProbeSettings(), listProbes()]);
      error = null;
    } catch (e) {
      error = text(e);
    }
  }
  load();

  async function probeNow() {
    running = true;
    try {
      report = await runProbes();
      error = null;
    } catch (e) {
      error = text(e);
    } finally {
      running = false;
    }
  }

  // ---- a section's rows: key, value, source ----

  type Row = { key: string; value: string; source: string };
  const sourceOf = (key: string) => report?.sources[key] ?? 'detected';

  function rows(section: 'libraries' | 'accelerators' | 'labels'): Row[] {
    const map = report?.capabilities[section] ?? {};
    return Object.entries(map).map(([k, v]) => ({ key: k, value: v, source: sourceOf(`${section}.${k}`) }));
  }
  const sections = $derived([
    { id: 'libraries', title: 'Libraries', value: 'Version', rows: rows('libraries') },
    { id: 'accelerators', title: 'Accelerators', value: 'Version', rows: rows('accelerators') },
    { id: 'labels', title: 'Labels', value: 'Value', rows: rows('labels') },
  ] as const);

  const caps = $derived(report?.capabilities);
  const failed = $derived(report?.probes.filter((p) => !p.ok).length ?? 0);
  const time = (ms: number) => new Date(ms).toLocaleString();

  // ---- uploads ----

  let adding = $state<{ file: File | null; name: string; os: string; arch: string; busy: boolean; error: string | null } | null>(null);
  let removing = $state<Probe | null>(null);

  function startUpload(replace?: Probe) {
    adding = { file: null, name: replace?.name ?? '', os: replace?.os ?? '', arch: replace?.arch ?? '', busy: false, error: null };
  }

  function picked(e: Event) {
    const file = (e.currentTarget as HTMLInputElement).files?.[0] ?? null;
    if (!adding || !file) return;
    adding.file = file;
    if (!adding.name) {
      adding.name = probeName(file.name);
      const lower = file.name.toLowerCase();
      if (!adding.os && lower.endsWith('.ps1')) adding.os = 'windows';
    }
  }

  async function submitUpload(e: SubmitEvent) {
    e.preventDefault();
    if (!adding?.file) return;
    adding.busy = true;
    adding.error = null;
    try {
      await uploadProbe(adding.name, adding.file, adding.os, adding.arch);
      adding = null;
      [uploads, report] = await Promise.all([listProbes(), getCapabilities()]);
    } catch (err) {
      if (adding) {
        adding.error = err instanceof ApiError && err.details.length ? `${err.message}: ${err.details.join('; ')}` : text(err);
        adding.busy = false;
      }
    }
  }

  const uploadRun = (name: string) => report?.probes.find((p) => p.source === 'upload' && p.name === name);
</script>

<TokenPrompt />

{#if error}<div class="notice danger" role="alert">{error}</div>{/if}

{#if !report || !caps}
  <div class="card pad muted">Loading…</div>
{:else}
  <div class="bar">
    <span class="muted small">
      {#if report.probe_time}Probes last ran {time(report.probe_time)}{:else}No probe has run yet{/if}
      {#if failed}· <span class="danger-text">{failed} failed</span>{/if}
    </span>
    <span class="grow"></span>
    <button class="btn" type="button" disabled={running} onclick={probeNow}>
      <RotateCw size={16} strokeWidth={1.75} />{running ? 'Running…' : 'Run probes now'}
    </button>
  </div>

  <div class="grid">
    <dl class="card pad">
      <dt>Platform</dt><dd class="mono">{caps.os}-{caps.arch}</dd>
      <dt>C library</dt>
      <dd>{#if caps.libc}<span class="mono">{caps.libc.name} {caps.libc.version ?? '(version unknown)'}</span>{:else}<span class="muted">none detected</span>{/if}</dd>
      <dt>Cores</dt><dd class="mono">{caps.cores || '—'}</dd>
      <dt>CPU features</dt>
      <dd class="badges">
        {#each caps.cpu_features ?? [] as f (f)}<span class="badge mono">{f}</span>{:else}<span class="muted">none detected</span>{/each}
      </dd>
    </dl>
  </div>

  {#each sections as s (s.id)}
    <section>
      <h3>{s.title}</h3>
      {#if s.rows.length}
        <table class="table card">
          <thead><tr><th>Name</th><th>{s.value}</th><th>Source</th></tr></thead>
          <tbody>
            {#each s.rows as r (r.key)}
              <tr><td class="mono">{r.key}</td><td class="mono">{r.value}</td><td class="muted">{r.source}</td></tr>
            {/each}
          </tbody>
        </table>
      {:else}
        <p class="muted small">None. Declare them in <span class="mono">[capabilities]</span>, or let a probe find them.</p>
      {/if}
    </section>
  {/each}

  <section>
    <h3>Devices</h3>
    {#if caps.devices?.length}
      <table class="table card">
        <thead><tr><th>Class</th><th>Name</th><th>Label</th><th>Source</th></tr></thead>
        <tbody>
          {#each caps.devices as d (`${d.class}:${d.name}`)}
            <tr>
              <td class="mono">{d.class}</td><td class="mono">{d.name}</td><td>{d.label ?? ''}</td>
              <td class="muted">{sourceOf(`devices.${d.class}:${d.name}`)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    {:else}
      <p class="muted small">None.</p>
    {/if}
  </section>

  <section>
    <h3>Probe runs</h3>
    {#if report.probes.length}
      <table class="table card">
        <thead><tr><th>Probe</th><th>From</th><th>Result</th><th>Ran</th></tr></thead>
        <tbody>
          {#each report.probes as p (`${p.source}/${p.name}`)}
            <tr>
              <td class="mono">{p.name}</td>
              <td class="muted">{p.source}</td>
              <td>
                {#if p.ok}<span class="badge ok">ok</span>{:else}<span class="badge danger">failed</span>{/if}
                {#if p.error}<div class="small danger-text">{p.error}</div>{/if}
                {#if p.added?.length}<div class="small">added <span class="mono">{p.added.join(', ')}</span></div>{/if}
                {#if p.clashes?.length}<div class="small warn-text">ignored (another value known): <span class="mono">{p.clashes.join(', ')}</span></div>{/if}
                {#each p.warnings ?? [] as w, i (i)}<div class="small warn-text">{w}</div>{/each}
                {#if p.other && Object.keys(p.other).length}<div class="small muted">unknown sections kept: <span class="mono">{Object.keys(p.other).join(', ')}</span></div>{/if}
              </td>
              <td class="muted small nowrap">{time(p.run_time)} · {p.duration_ms} ms</td>
            </tr>
          {/each}
        </tbody>
      </table>
    {:else}
      <p class="muted small">
        No probes. They come from <span class="mono">[capabilities] probes_dir</span>, from installed plugins, and from uploads below.
      </p>
    {/if}
  </section>

  <section>
    <div class="bar">
      <h3>Uploaded probes</h3>
      <span class="grow"></span>
      {#if settings?.allow_upload}
        <button class="btn" type="button" onclick={() => startUpload()}><Upload size={16} strokeWidth={1.75} />Upload probe…</button>
      {/if}
    </div>
    <p class="muted small">
      Kept in the main database: every server sharing it runs them (those for its OS and architecture).
      {#if settings && !settings.allow_upload}Uploads are off: set <span class="mono">[capabilities] allow_probe_upload = true</span>.{/if}
    </p>
    {#if uploads.length}
      <table class="table card">
        <thead><tr><th>Name</th><th>Runs on</th><th>Size</th><th>Here</th><th>Updated</th><th></th></tr></thead>
        <tbody>
          {#each uploads as u (u.name)}
            {@const run = uploadRun(u.name)}
            <tr>
              <td class="mono">{u.name}</td>
              <td class="mono">{u.os ?? 'any OS'} / {u.arch ?? 'any arch'}</td>
              <td class="nowrap">{formatBytes(u.size)}</td>
              <td>
                {#if !run}<span class="muted small">not run here</span>
                {:else if run.ok}<span class="badge ok">ok</span>
                {:else}<span class="badge danger" title={run.error ?? ''}>failed</span>{/if}
              </td>
              <td class="muted small nowrap">{time(u.update_time)}</td>
              <td class="actions">
                <a class="btn ghost icon" href={probeContentUrl(u.name)} download={u.name} title="Download" aria-label="Download {u.name}"><Download size={16} strokeWidth={1.75} /></a>
                {#if settings?.allow_upload}
                  <button class="btn ghost icon" type="button" title="Replace" aria-label="Replace {u.name}" onclick={() => startUpload(u)}><Upload size={16} strokeWidth={1.75} /></button>
                {/if}
                <button class="btn ghost icon" type="button" title="Delete" aria-label="Delete {u.name}" onclick={() => (removing = u)}><Trash size={16} strokeWidth={1.75} /></button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    {:else}
      <p class="muted small">None.</p>
    {/if}
  </section>
{/if}

{#if adding}
  <Modal title="Upload a probe" size="sm" onclose={() => (adding = null)}>
    <form class="form" onsubmit={submitUpload}>
      <label>
        <span>File</span>
        <input class="input" type="file" required onchange={picked} />
        <span class="muted small">A program, or a <span class="mono">.sh</span> / <span class="mono">.ps1</span> script, that prints its findings as JSON.{#if settings} At most {formatBytes(settings.max_bytes)}.{/if}</span>
      </label>
      <label>
        <span>Name</span>
        <input class="input mono" bind:value={adding.name} required maxlength="100" pattern="[A-Za-z0-9_\-][A-Za-z0-9._\-]*" />
        <span class="muted small">Uploading under an existing name replaces that probe.</span>
      </label>
      <div class="row">
        <label>
          <span>Only on OS</span>
          <input class="input mono" bind:value={adding.os} placeholder="any" pattern="[a-z0-9_]*" />
        </label>
        <label>
          <span>Only on architecture</span>
          <input class="input mono" bind:value={adding.arch} placeholder="any" pattern="[a-z0-9_]*" />
        </label>
      </div>
      {#if adding.error}<div class="notice danger" role="alert">{adding.error}</div>{/if}
      <div class="bar">
        <span class="grow"></span>
        <button class="btn" type="button" onclick={() => (adding = null)}>Cancel</button>
        <button class="btn primary" type="submit" disabled={adding.busy || !adding.file}>{adding.busy ? 'Uploading…' : 'Upload'}</button>
      </div>
    </form>
  </Modal>
{/if}

{#if removing}
  {@const probe = removing}
  <ConfirmDialog
    title="Delete probe {probe.name}?"
    confirm="Delete"
    danger
    onclose={() => (removing = null)}
    onconfirm={async () => {
      await deleteProbe(probe.name);
      [uploads, report] = await Promise.all([listProbes(), getCapabilities()]);
    }}
  >
    <p>Every server sharing this database stops running it, and what it found goes from their capabilities.</p>
  </ConfirmDialog>
{/if}

<style>
  .grow {
    flex: 1;
  }
  .pad {
    padding: var(--space-4);
  }
  .small {
    font-size: var(--text-sm);
  }
  .nowrap {
    white-space: nowrap;
  }
  .bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
    gap: var(--space-3);
  }
  dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: var(--space-2) var(--space-4);
    margin: 0;
  }
  dt {
    color: var(--text-muted);
  }
  dd {
    margin: 0;
  }
  .badges {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1);
  }
  section {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }
  h3 {
    margin: 0;
    font-size: var(--text-md);
  }
  p {
    margin: 0;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: var(--space-1);
  }
  .danger-text {
    color: var(--danger);
  }
  .warn-text {
    color: var(--warn);
  }
  .form {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }
  .form label {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }
  .row {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: var(--space-3);
  }
</style>
