<script lang="ts">
  // A node's settings, saved to the scene's draft: its name, how it's
  // launched, its launch args as a form generated from the plugin's
  // launch-args schema (secrets set / replaced / cleared, uploads picked or
  // uploaded, code in an editor, configured fields read-only), its run-time
  // settings, and for remote nodes their identity and authentication.
  // Problems (a refused save's, else the draft check's) show next to their
  // fields.
  import { setContext, untrack } from 'svelte';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Copy from '@lucide/svelte/icons/copy';
  import X from '@lucide/svelte/icons/x';
  import SchemaField from '../form/SchemaField.svelte';
  import TunnelSettings from './TunnelSettings.svelte';
  import { isBuiltin, isTunnel } from '../../lib/tunnels';
  import { ApiError } from '../../lib/api';
  import { getPluginSettings } from '../../lib/plugins';
  import {
    clone,
    getPath,
    kindOf,
    labelOf,
    newToken,
    setPath,
    sortErrors,
    topFields,
    PLATFORM_CONTEXT,
    type FieldErrors,
    type Schema,
  } from '../../lib/schemaForm';
  import {
    getDefinitions,
    getNodeSchemas,
    getTemplate,
    putUpload,
    updateDraftNode,
    type InjectPreset,
    type GraphNode,
    type Plugin,
    type SceneDefaults,
    type SchemaField as SchemaFieldTree,
    type Upload,
  } from '../../lib/sceneView';
  import { codeFieldScope } from '../../lib/lua/scope';
  import CodeEditor from '../form/CodeEditor.svelte';
  import type { Scope } from '../../lib/lua/types';
  import { formatBytes, safeUploadName } from './uploads';
  import { getInfo, type ServerInfo } from '../../lib/server';
  import { fits, pickStore, type StoreRole } from '../../lib/queueStores';
  import { cluster } from '../../lib/cluster.svelte';
  import { readReplicas, toReplicaForm, type Replicas } from '../../lib/slots';
  import { familyLabel, isEditable, joinGroup, leaveGroup, policySummary, threadsText, withGroups, type NodeThreads, type SceneGroup } from '../../lib/groups';

  let {
    readonly = false,
    sceneId,
    node,
    plugin,
    schema,
    uploads,
    problems,
    sceneDefaults = {},
    sceneGroups = [],
    groupMembers = new Map(),
    currentGroups = [],
    threads = null,
    savedToken = null,
    graphSaved = null,
    graphField = null,
    onopengraph,
    justSaved = false,
    inject = [],
    onsaved,
  }: {
    /** Only to look at (a managed scene's node). */
    readonly?: boolean;
    sceneId: string;
    node: GraphNode;
    plugin: Plugin | null;
    schema: Schema | null;
    uploads: Upload[];
    /** The draft check's (or live check's) lines about this node. */
    problems: string[];
    /** The scene's defaults for its nodes (the draft's, if any). */
    sceneDefaults?: SceneDefaults;
    /** The scene's groups (the draft's, if any). */
    sceneGroups?: SceneGroup[];
    groupMembers?: Map<string, Set<string>>;
    /** The node's groups as they are now (they can change while the form is open). */
    currentGroups?: string[];
    /** The core count the check says it gets. */
    threads?: NodeThreads | null;
    /** A token generated before the last save, still shown to copy. */
    savedToken?: string | null;
    /** The launch args a save from the graph editor left: the form follows them. */
    graphSaved?: { keys: string[]; args: Record<string, unknown> } | null;
    /** The setting the Graph tab edits, if any. */
    graphField?: string | null;
    onopengraph?: () => void;
    /** The form was just re-created after a save. */
    justSaved?: boolean;
    /** The node's inject presets as last saved (kept as they are). */
    inject?: InjectPreset[];
    onsaved: (saved: GraphNode, token: string | null) => void;
  } = $props();

  // ---- the form's state, from the node as it was when the form opened ----

  type Config = Record<string, unknown>;
  const original: Config = untrack(() => clone(node.config) ?? {});
  let name = $state(untrack(() => node.name ?? ''));
  let launch = $state<'local' | 'remote'>(
    (original.launch as 'local' | 'remote') ?? (untrack(() => plugin?.remote_only) ? 'remote' : 'local'),
  );
  let args = $state<Record<string, unknown>>(clone((original.launch_args as Record<string, unknown>) ?? {}));
  let runtime = $state<Record<string, unknown>>(clone((original.runtime as Record<string, unknown>) ?? {}));
  // A partitioned scene: the key its new traces' slots come from, and
  // whether it runs on every host (cluster mode).
  const originalPartition =
    (original.partition as
      | { key?: string[]; constant?: string; template?: string; lua?: string; run?: 'every_host' | 'one_host' }
      | undefined) ?? {};
  let partitionKey = $state((originalPartition.key ?? []).join(', '));
  let partitionConstant = $state(originalPartition.constant ?? '');
  let partitionTemplate = $state(originalPartition.template ?? '');
  let partitionLua = $state(originalPartition.lua ?? '');
  let keyKind = $state<'fields' | 'constant' | 'template' | 'lua'>(
    originalPartition.constant !== undefined
      ? 'constant'
      : originalPartition.template !== undefined
        ? 'template'
        : originalPartition.lua !== undefined
          ? 'lua'
          : 'fields',
  );
  // Dedup (`runtime.dedup`): sinks and transforms; off without a key.
  type DedupConfig = { key?: string[]; template?: string; lua?: string; window?: string; max_keys?: number; store?: boolean };
  const originalDedup: DedupConfig = ((original.runtime as Config | undefined)?.dedup as DedupConfig | undefined) ?? {};
  let dedupKind = $state<'fields' | 'template' | 'lua'>(
    originalDedup.template !== undefined ? 'template' : originalDedup.lua !== undefined ? 'lua' : 'fields',
  );
  let dedupKey = $state((originalDedup.key ?? []).join(', '));
  let dedupTemplate = $state(originalDedup.template ?? '');
  let dedupLua = $state(originalDedup.lua ?? '');
  let dedupWindow = $state(originalDedup.window ?? '');
  let dedupMaxKeys = $state(originalDedup.max_keys !== undefined ? String(originalDedup.max_keys) : '');
  let dedupStore = $state(originalDedup.store ?? false);
  /** The key it has, filled in. */
  const keyed = $derived(
    (keyKind === 'fields' && !!partitionKey.trim()) ||
      (keyKind === 'template' && !!partitionTemplate.trim()),
  );
  /** '': the plugin's default. */
  let partitionRun = $state<'' | 'every_host' | 'one_host'>(originalPartition.run ?? '');
  /** Where it runs when it doesn't say, by its type and its plugin's manifest. */
  const defaultRun = $derived.by(() => {
    if (node.type !== 'SOURCE') return 'every instance running the scene';
    switch (plugin?.partitioning) {
      case 'every_host':
        return 'every instance running the scene (each gets its share of the input)';
      case 'filtered':
        return keyed && (plugin?.filter_keys ?? ['fields']).includes(keyKind as 'fields' | 'template')
          ? 'every instance running the scene (each reads its slots’ share)'
          : `one instance (slot 0’s); with ${(plugin?.filter_keys ?? ['fields']).includes('template') ? 'key fields or a template' : 'key fields'}, every instance, each reading its slots’ share`;
      default:
        return 'one instance (slot 0’s)';
    }
  });
  /** A cool scene (cluster mode): its nodes run as replicas. */
  const cool = $derived(!!cluster.instanceId && sceneDefaults.mode === 'cool');
  // A partitioned scene's producers, and a cool scene's sources (the key
  // their traces get, which keyed nodes fall back on).
  const partitioned = $derived(
    !!cluster.instanceId && ((!!sceneDefaults.partitioning && node.type !== 'SINK') || (cool && node.type === 'SOURCE')),
  );
  // A cool scene's node: its replicas, and how they share its queue.
  type Delivery = { type: 'shared' | 'keyed' | 'broadcast'; partitions?: number; key?: string[]; constant?: string; template?: string; lua?: string };
  const originalDelivery = (original.delivery as Delivery | undefined) ?? { type: 'shared' };
  let replicaForm = $state(toReplicaForm(original.replicas as Replicas | undefined));
  const replicaCheck = $derived(readReplicas(replicaForm));
  let deliveryType = $state<Delivery['type']>(originalDelivery.type);
  let deliveryPartitions = $state(originalDelivery.partitions !== undefined ? String(originalDelivery.partitions) : '');
  let deliveryKey = $state((originalDelivery.key ?? []).join(', '));
  /** A key the form doesn't edit (a constant, template or script set through the API), kept while no fields are given. */
  const otherKey = originalDelivery.constant !== undefined || originalDelivery.template !== undefined || originalDelivery.lua !== undefined;
  const partitionsProblem = $derived.by(() => {
    const t = deliveryPartitions.trim();
    if (!t || deliveryType !== 'keyed') return null;
    const n = Number(t);
    return Number.isInteger(n) && n >= 1 && n <= 4096 ? null : 'Partitions: a whole number from 1 to 4096';
  });
  let remote = $state<Config>({
    remote_id: original.remote_id,
    auth: original.auth,
    require_tls: original.require_tls,
    tls: original.tls,
    configurator: original.configurator,
  });
  /** Secrets to replace (a value) or clear (`null`); others are kept. */
  let secretEdits = $state<Record<string, string | null>>({});
  /** A token generated in this form, shown until the form closes. */
  let token = $state<string | null>(null);
  let dirty = $state(false);
  /** Membership changed in this form; until then it follows the node. */
  let groupEdits = $state<string[] | null>(null);
  const memberOf = $derived(groupEdits ?? currentGroups);
  let groupNote = $state<string | null>(null);

  function toggleGroup(id: string, on: boolean) {
    groupNote = null;
    if (on) {
      const joined = joinGroup(sceneGroups, groupMembers, node.id, memberOf, id);
      if (joined.problem) {
        groupNote = joined.problem;
        return;
      }
      groupEdits = joined.ids;
    } else {
      groupEdits = leaveGroup(sceneGroups, groupMembers, memberOf, id);
    }
    touch();
  }

  /** A node type built into the server: it runs here, never remote. */
  const builtin = $derived(isBuiltin(node.plugin_id));
  const secrets = $derived(untrack(() => node.launch_args_secrets));
  const configured = $derived(launch === 'local' ? (plugin?.configured_fields ?? []) : []);
  // The server's platform: a remote node runs elsewhere, so nothing's hidden.
  let serverPlatform = $state<string | null>(null);
  getPluginSettings().then((s) => (serverPlatform = s.platform)).catch(() => {});
  const nodePlatform = $derived(launch === 'local' ? serverPlatform : null);
  setContext(PLATFORM_CONTEXT, () => nodePlatform);
  const groups = $derived(schema ? topFields(schema, configured, nodePlatform, args) : []);

  // A save from the graph editor: its setting, the files it added and what
  // the configurator set. Other edits in this form stay.
  $effect(() => {
    const saved = graphSaved;
    if (!saved) return;
    untrack(() => {
      const touched = new Set([...(graphField ? [graphField] : []), ...configured, ...saved.keys.filter((k) => Array.isArray(saved.args[k]))]);
      for (const key of touched) args = setPath(args, [key], saved.args[key]);
    });
  });

  // ---- errors ----

  let saveErrors = $state<FieldErrors | null>(null);
  let saveMessage = $state<string | null>(untrack(() => (justSaved ? 'Saved to the draft.' : null)));
  const errors = $derived(saveErrors ?? sortErrors(problems, node.id));

  function touch() {
    dirty = true;
    saveMessage = null;
  }

  function setArg(key: string, value: unknown) {
    args = setPath(args, [key], value);
    if (prefilled.has(key)) prefilled = new Set([...prefilled].filter((k) => k !== key));
    touch();
  }

  function setRuntime(path: string[], value: unknown) {
    runtime = setPath(runtime, path, value);
    touch();
  }

  function setRemote(path: string[], value: unknown) {
    remote = setPath(remote, path, value);
    touch();
  }

  // ---- uploads for `"source": "upload"` fields ----

  let uploading = $state<string | null>(null);
  async function uploadFor(key: string, file: File | undefined) {
    if (!file) return;
    uploading = key;
    try {
      const saved = await putUpload(sceneId, node.id, safeUploadName(file.name), file);
      setArg(key, saved.name);
    } catch (e) {
      const error = e instanceof ApiError ? e : new ApiError(0, String(e));
      saveErrors = { ...errors, args: new Map(errors.args).set(key, [error.message, ...error.details]) };
    } finally {
      uploading = null;
    }
  }

  /** A list upload field's names. */
  function namesOf(key: string): string[] {
    const v = args[key];
    return Array.isArray(v) ? v.filter((n): n is string => typeof n === 'string') : [];
  }

  /** Sets a list upload field (an empty list leaves it out). */
  function setNames(key: string, names: string[]) {
    setArg(key, names.length ? names : undefined);
  }

  /** Uploads files and adds them to a list field, in order. */
  async function uploadInto(key: string, files: FileList | null | undefined) {
    if (!files?.length) return;
    uploading = key;
    try {
      const names = namesOf(key);
      for (const file of Array.from(files)) {
        const saved = await putUpload(sceneId, node.id, safeUploadName(file.name), file);
        if (!names.includes(saved.name)) names.push(saved.name);
        setNames(key, [...names]);
      }
    } catch (e) {
      const error = e instanceof ApiError ? e : new ApiError(0, String(e));
      saveErrors = { ...errors, args: new Map(errors.args).set(key, [error.message, ...error.details]) };
    } finally {
      uploading = null;
    }
  }

  // ---- what code fields see (Lua completion) ----

  /** The plugin's definitions files, by path, once loaded. */
  let definitions = $state(new Map<string, string>());
  $effect(() => {
    if (!plugin || !schema) return;
    const paths = new Set<string>();
    const walk = (s: unknown) => {
      if (!s || typeof s !== 'object') return;
      const code = (s as Schema)['x-flwrs-code'];
      if (code?.definitions) paths.add(code.definitions);
      Object.values(s).forEach(walk);
    };
    walk(schema);
    const p = plugin;
    for (const path of paths) {
      getDefinitions(p.id, p.version, path).then((text) => {
        if (text !== null) definitions = new Map(untrack(() => definitions)).set(path, text);
      });
    }
  });

  // ---- templates (`x-flwrs-template`): empty fields start with them ----

  /** The plugin's template files, by path, once loaded. */
  let templates = $state(new Map<string, string>());
  /** Top-level fields filled with their template when the form opened (not an edit yet). */
  let prefilled = $state(new Set<string>());
  $effect(() => {
    if (!plugin || !schema) return;
    const paths = new Set<string>();
    const walk = (s: unknown) => {
      if (!s || typeof s !== 'object') return;
      const path = (s as Schema)['x-flwrs-template'];
      if (typeof path === 'string') paths.add(path);
      Object.values(s).forEach(walk);
    };
    walk(schema);
    const p = plugin;
    const top = untrack(() => groups.flatMap((g) => g.fields));
    for (const path of paths) {
      getTemplate(p.id, p.version, path).then((text) => {
        if (text === null) return;
        templates = new Map(untrack(() => templates)).set(path, text);
        // Fill the empty top-level fields that use it; the form stays clean
        // until the user edits (saving then keeps the text).
        untrack(() => {
          for (const field of top) {
            if (field.schema['x-flwrs-template'] !== path || field.secret || field.upload || field.configured) continue;
            if (args[field.key] !== undefined || prefilled.has(field.key)) continue;
            // Text for a field that takes text, else the JSON value the file holds.
            const kind = kindOf(field.schema);
            let value: unknown = text;
            if (kind !== 'string' && kind !== 'code' && kind !== 'document') {
              try {
                value = JSON.parse(text);
              } catch {
                continue;
              }
            }
            args = setPath(args, [field.key], value);
            prefilled = new Set([...prefilled, field.key]);
          }
        });
      });
    }
  });
  const templateOf = (s: Schema) => (s['x-flwrs-template'] ? templates.get(s['x-flwrs-template']) : undefined);

  /** The node's payload schemas for the settings as edited (`In` / `Out` in code). */
  let nodeSchemas = $state<{ in: SchemaFieldTree[] | null; out: SchemaFieldTree[] | null } | null>(null);
  let schemasTimer: ReturnType<typeof setTimeout> | undefined;
  $effect(() => {
    if (!plugin || !groups.some((g) => g.fields.some((f) => f.schema['x-flwrs-code']))) return;
    const snapshot = JSON.stringify(args);
    const id = plugin.id;
    clearTimeout(schemasTimer);
    schemasTimer = setTimeout(
      () => {
        getNodeSchemas(id, JSON.parse(snapshot))
          .then((s) => (nodeSchemas = s))
          .catch(() => {});
      },
      untrack(() => nodeSchemas) ? 800 : 0,
    );
    return () => clearTimeout(schemasTimer);
  });

  function codeScope(s: Schema): Scope | null {
    const code = s['x-flwrs-code'];
    if (!code || code.language !== 'lua') return null;
    return codeFieldScope(code, code.definitions ? definitions.get(code.definitions) : undefined, nodeSchemas);
  }

  // ---- save ----

  function buildConfig(): Config {
    let config: Config = withGroups({ ...original, launch }, memberOf);
    // The presets as last saved (the Inject tab may have changed them since).
    if (inject.length) config.inject = inject;
    else delete config.inject;
    const key = partitionKey
      .split(',')
      .map((k) => k.trim())
      .filter(Boolean);
    if (cool) {
      if (replicaCheck.value) config.replicas = replicaCheck.value;
      else delete config.replicas;
      if (node.type === 'SOURCE' || deliveryType === 'shared') delete config.delivery;
      else if (deliveryType === 'broadcast') config.delivery = { type: 'broadcast' };
      else {
        const fields = deliveryKey
          .split(',')
          .map((k) => k.trim())
          .filter(Boolean);
        const kept = fields.length
          ? { key: fields }
          : Object.fromEntries(Object.entries(originalDelivery).filter(([k]) => ['constant', 'template', 'lua'].includes(k)));
        config.delivery = {
          type: 'keyed',
          ...(deliveryPartitions.trim() ? { partitions: Number(deliveryPartitions.trim()) } : {}),
          ...kept,
        };
      }
    }
    if (partitioned) {
      const partition = {
        ...(keyKind === 'fields' && key.length ? { key } : {}),
        ...(keyKind === 'constant' && partitionConstant ? { constant: partitionConstant } : {}),
        ...(keyKind === 'template' && partitionTemplate.trim() ? { template: partitionTemplate } : {}),
        ...(keyKind === 'lua' && partitionLua.trim() ? { lua: partitionLua } : {}),
        ...(partitionRun && !cool ? { run: partitionRun } : {}),
      };
      if (Object.keys(partition).length) config.partition = partition;
      else delete config.partition;
    }
    const launchArgs: Record<string, unknown> = { ...args };
    for (const [key, value] of Object.entries(secretEdits)) launchArgs[key] = value;
    config = setPath(config, ['launch_args'], Object.keys(launchArgs).length ? launchArgs : undefined);
    const dedupFields = dedupKey
      .split(',')
      .map((k) => k.trim())
      .filter(Boolean);
    const dedupBy: DedupConfig | null =
      dedupKind === 'fields' && dedupFields.length
        ? { key: dedupFields }
        : dedupKind === 'template' && dedupTemplate.trim()
          ? { template: dedupTemplate }
          : dedupKind === 'lua' && dedupLua.trim()
            ? { lua: dedupLua }
            : null;
    const runtimeConfig: Record<string, unknown> = { ...runtime };
    if (node.type !== 'SOURCE') {
      if (dedupBy)
        runtimeConfig.dedup = {
          ...dedupBy,
          ...(dedupWindow.trim() ? { window: dedupWindow.trim() } : {}),
          ...(dedupMaxKeys.trim() ? { max_keys: Number(dedupMaxKeys.trim()) } : {}),
          ...(dedupStore ? { store: true } : {}),
        };
      else delete runtimeConfig.dedup;
    }
    config = setPath(config, ['runtime'], Object.keys(runtimeConfig).length ? runtimeConfig : undefined);
    for (const key of ['remote_id', 'auth', 'require_tls', 'tls', 'configurator', 'token']) delete config[key];
    if (launch === 'remote') {
      for (const [key, value] of Object.entries(remote)) if (value !== undefined && value !== '') config[key] = value;
      if (token) config.token = token;
    }
    return config;
  }

  let saving = $state(false);
  /** What the last save had to say (e.g. the state starting over elsewhere). */
  let saveWarnings = $state<string[]>([]);
  async function save(event: SubmitEvent) {
    event.preventDefault();
    saving = true;
    saveMessage = null;
    saveWarnings = [];
    try {
      const saved = await updateDraftNode(sceneId, node.id, { name: name.trim() || null, plugin_id: node.plugin_id, config: buildConfig() });
      saveWarnings = saved.warnings ?? [];
      saveErrors = null;
      secretEdits = {};
      groupEdits = null;
      dirty = false;
      onsaved(saved, token);
    } catch (e) {
      const error = e instanceof ApiError ? e : new ApiError(0, String(e));
      const sorted = sortErrors(error.details);
      if (!error.details.length) sorted.other.push(error.message);
      else sorted.other.unshift(error.message);
      saveErrors = sorted;
    } finally {
      saving = false;
    }
  }

  // ---- run-time settings shown in the form (others are kept as they are) ----

  type Unit = 'bytes' | 'ms';
  const RUNTIME: { path: string[]; label: string; hint?: string; type: 'number' | 'when_full' | 'tri' | 'store'; unit?: Unit }[] = [
    { path: ['is_critical_path'], label: 'Critical', hint: 'if it fails, the whole scene fails; otherwise only this node goes offline', type: 'tri' },
    { path: ['queue', 'capacity'], label: 'Queue capacity (events)', type: 'number' },
    { path: ['queue', 'max_bytes'], label: 'Queue size (bytes)', type: 'number', unit: 'bytes' },
    { path: ['queue', 'when_full'], label: 'When the queue is full', type: 'when_full' },
    { path: ['queue', 'block_timeout_ms'], label: 'Block timeout (ms)', type: 'number', unit: 'ms' },
    { path: ['queue', 'durable'], label: 'Durable queue (survives a restart)', type: 'tri' },
    { path: ['queue', 'spill', 'enabled'], label: 'Spill to disk when memory is short', type: 'tri' },
    { path: ['queue', 'store'], label: 'Queue store', hint: 'where its queue keeps its events (a store in the server’s [stores]), unless one is set below for its kind of queue', type: 'store' },
    { path: ['queue', 'spill_store'], label: 'Spill queue store', hint: 'a spill queue’s store (a database or file store, never a message broker)', type: 'store' },
    { path: ['queue', 'durable_store'], label: 'Durable queue store', hint: 'a durable queue’s store, in a hot scene', type: 'store' },
    { path: ['delivery', 'max_attempts'], label: 'Delivery attempts', hint: 'then the event is dead-lettered', type: 'number' },
    { path: ['delivery', 'retry_delay_ms'], label: 'Retry delay (ms)', type: 'number', unit: 'ms' },
    { path: ['init_timeout_ms'], label: 'Start timeout (ms)', type: 'number', unit: 'ms' },
    { path: ['restart_delay_ms'], label: 'Restart delay (ms)', type: 'number', unit: 'ms' },
    { path: ['max_restarts'], label: 'Failed launches before giving up', hint: '0 = fail on the first failed launch, -1 = try forever. Empty = 5 for a critical or just-updated node until it first runs, otherwise no limit', type: 'number' },
    { path: ['reconnect_timeout_ms'], label: 'Reconnect timeout (ms)', type: 'number', unit: 'ms' },
    { path: ['shutdown_grace_ms'], label: 'Shutdown grace (ms)', type: 'number', unit: 'ms' },
    { path: ['kill_grace_ms'], label: 'Kill grace (ms)', type: 'number', unit: 'ms' },
  ];
  // What the assigner sets aside for the node on an instance (cluster mode).
  const REQUESTS = [
    { path: ['requests', 'cpu'], label: 'Requested cores', hint: 'cluster mode: the scene goes only to an instance with this much left of its capacity (its nodes’ requests summed); fractions allowed', type: 'number' as const, step: 'any' },
    { path: ['requests', 'memory_bytes'], label: 'Requested memory (bytes)', hint: 'cluster mode: as the cores, against the instance’s memory where it’s known', type: 'number' as const, unit: 'bytes' as const },
  ];
  const LOSSY = { path: ['allow_lossy_moves'], label: 'Rebalancing may lose its local state', hint: 'cluster mode: automatic rebalancing may move the scene though a move loses what this node keeps in its folder (unset: the scene’s default); failover and drains move it regardless', type: 'tri' as const };
  const COOL_STORE = { path: ['queue', 'cool_store'], label: 'Shared queue store', hint: 'cluster mode: the store of this cool node’s queue, shared by its replicas (a database or message broker)', type: 'store' as const };
  // Flow limits: a change reconnects the plugin (no restart).
  const PRODUCER_FLOW = [
    { path: ['credit_window'], label: 'Credit window (events)', hint: 'events the plugin may have sent that the server hasn’t routed yet', type: 'number' as const },
    { path: ['credit_bytes'], label: 'Credit window (bytes)', hint: 'event bytes the plugin may have sent that the server hasn’t routed yet (plugins that count bytes; never below the event size limit)', type: 'number' as const, unit: 'bytes' as const },
  ];
  const CONSUMER_FLOW = [
    { path: ['max_unacked_bytes'], label: 'Unacked bytes at most', hint: 'event bytes sent to the plugin and not acknowledged yet (one event may go past it); lowers what the plugin asks for', type: 'number' as const, unit: 'bytes' as const },
  ];
  const runtimeFields = $derived([
    ...(plugin?.takes_threads && launch === 'local' ? [{ path: ['threads'], label: 'Cores the plugin may use', type: 'number' as const }] : []),
    ...RUNTIME,
    ...(node.type !== 'SINK' ? PRODUCER_FLOW : []),
    ...(node.type !== 'SOURCE' ? CONSUMER_FLOW : []),
    ...(cool ? [COOL_STORE] : []),
    ...(cluster.instanceId && launch === 'local' ? [...REQUESTS, LOSSY] : []),
  ]);

  // ---- what an empty setting means: its actual default ----

  const ms = (n: number) => (n >= 60_000 && n % 60_000 === 0 ? `${n / 60_000} min` : n % 1000 === 0 ? `${n / 1000} s` : `${n} ms`);
  const WHEN_FULL: Record<string, string> = { block: 'block', drop_newest: 'drop the newest', drop_oldest: 'drop the oldest' };
  /** The default's text for a run-time setting (shown as `Default (…)`). */
  function runtimeDefault(path: string[], unit?: Unit): string {
    const value = plugin ? getPath(plugin.node_defaults, path) : undefined;
    const key = path.join('.');
    if (key === 'queue.durable') {
      const durable = typeof value === 'boolean' ? value : (sceneDefaults.durable ?? false);
      return durable ? 'on' : 'off';
    }
    if (key === 'queue.when_full') return typeof value === 'string' ? (WHEN_FULL[value] ?? value) : 'block';
    if (key === 'queue.store') return sceneDefaults.queue_store ?? serverInfo?.queue_store ?? '';
    const role = ROLE_OF[key];
    if (role) {
      const scene = { any: sceneDefaults.queue_store, [role]: sceneDefaults[`${role}_queue_store`] };
      const server = serverInfo ? { any: serverInfo.queue_store, [role]: serverInfo[`${role}_queue_store`] } : {};
      const own = getPath(runtime, ['queue', 'store']);
      return pickStore(role, { any: typeof own === 'string' ? own : null }, scene, server);
    }
    if (!plugin) return '';
    if (key === 'max_restarts' && value === undefined) return 'automatic';
    if (key === 'max_restarts' && value === -1) return 'try forever';
    if (key === 'threads' && value === undefined) return 'the plugin decides';
    if (typeof value === 'boolean') return value ? 'on' : 'off';
    if (typeof value !== 'number') return '';
    if (unit === 'bytes') return formatBytes(value);
    if (unit === 'ms') return `${value} = ${ms(value)}`;
    return String(value);
  }
  /** A store setting's kind of queue (the umbrella has none). */
  const ROLE_OF: Record<string, StoreRole> = { 'queue.spill_store': 'spill', 'queue.durable_store': 'durable', 'queue.cool_store': 'cool' };
  /** The plugin sets no when-full policy: it depends on the graph. */
  const whenFullByGraph = $derived(!plugin || getPath(plugin.node_defaults, ['queue', 'when_full']) === undefined);
  const defaultLabel = (path: string[], unit?: Unit) => {
    const text = runtimeDefault(path, unit);
    return text ? `Default (${text})` : 'Default';
  };

  // Whether the hub has a TLS listener: token nodes then require TLS by default.
  let tlsAvailable = $state<boolean | null>(null);
  /** The server's stores (for the queue store). */
  let stores = $state<{ name: string; backend: string }[]>([]);
  /** The server's settings (its queue stores). */
  let serverInfo = $state<ServerInfo | null>(null);
  $effect(() => {
    getInfo()
      .then((info) => {
        tlsAvailable = info.hub_tls_address !== null;
        stores = info.stores;
        serverInfo = info;
      })
      .catch(() => {});
  });
  const sceneAuth = $derived(sceneDefaults.remote_auth ?? 'token');
  const sceneRequireTls = $derived(sceneDefaults.require_tls ?? tlsAvailable);

  const preview = (value: unknown) => (typeof value === 'string' ? value : JSON.stringify(value, null, 2));
  const fieldErrors = (key: string) => errors.args.get(key) ?? [];
  const copy = (text: string) => navigator.clipboard?.writeText(text).catch(() => {});
</script>

<form class="settings" onsubmit={save}>
  <fieldset class="plain" disabled={readonly}>
  <div class="scroll">
    <div class="row">
      <label class="field grow">
        Name
        <input class="input" bind:value={name} maxlength="200" placeholder={plugin?.name ?? node.plugin_id} oninput={touch} />
      </label>
      {#if !builtin}<label class="field">
        Runs
        <select
          class="input"
          bind:value={launch}
          onchange={touch}
          title={plugin?.remote_only ? 'A remote plugin definition: nothing of it runs on this server' : undefined}
        >
          <option value="local" disabled={plugin?.remote_only}>Here (local)</option>
          <option value="remote">Elsewhere (remote)</option>
        </select>
      </label>{/if}
    </div>

    {#if errors.other.length}
      <div class="notice danger" role="alert">
        <ul>{#each errors.other as e, i (i)}<li>{e}</li>{/each}</ul>
      </div>
    {/if}

    {#if !plugin}
      <div class="notice warn">Plugin <code>{node.plugin_id}</code> isn’t installed on this server: its settings can’t be shown as a form.</div>
    {/if}

    {#if launch === 'remote'}
      <section>
        <h3>Remote plugin</h3>
        <p class="hint">Someone else starts this plugin, possibly on another machine; it connects to this server’s hub.</p>
        <label class="field">
          Remote id
          <input class="input" value={(remote.remote_id as string) ?? ''} placeholder={node.id} oninput={(e) => setRemote(['remote_id'], e.currentTarget.value || undefined)} />
          <span class="hint">What the plugin is started with (<code>--id</code>); defaults to the node id. Survives export and import.</span>
        </label>
        <label class="field">
          Authenticates with
          <select class="input" value={(remote.auth as string) ?? ''} onchange={(e) => setRemote(['auth'], e.currentTarget.value || undefined)}>
            <option value="">The scene’s default ({sceneAuth === 'mtls' ? 'mTLS' : 'a token'})</option>
            <option value="token">A pre-shared token</option>
            <option value="mtls">A TLS client certificate (mTLS)</option>
          </select>
        </label>
        {#if remote.auth !== 'mtls'}
          <div class="field">
            Token
            {#if token ?? savedToken}
              {@const shown = (token ?? savedToken)!}
              <div class="token">
                <code>{shown}</code>
                <button class="btn ghost icon" type="button" title="Copy" aria-label="Copy the token" onclick={() => copy(shown)}><Copy size={14} strokeWidth={1.75} /></button>
              </div>
              <span class="hint">
                {token ? 'Saved with the node: copy it now, it isn’t shown again once this closes.' : 'Saved. Copy it now: it isn’t shown again once this closes.'}
                Start the plugin with it (<code>FLWRS_TOKEN</code> or <code>--token</code>).
              </span>
            {:else}
              <div class="row">
                <span class="badge {node.has_token ? 'ok' : 'warn'}">{node.has_token ? 'Set' : 'Not set'}</span>
                <button class="btn" type="button" onclick={() => { token = newToken(); touch(); }}>
                  {node.has_token ? 'Generate a new token' : 'Generate a token'}
                </button>
              </div>
            {/if}
          </div>
          <label class="field">
            Must use TLS
            <select class="input" value={remote.require_tls === undefined ? '' : String(remote.require_tls)} onchange={(e) => setRemote(['require_tls'], e.currentTarget.value === '' ? undefined : e.currentTarget.value === 'true')}>
              <option value="">The scene’s default{sceneRequireTls === null ? '' : sceneRequireTls ? ' (yes)' : ' (no)'}</option>
              <option value="true">Yes</option>
              <option value="false">No (plain TCP)</option>
            </select>
          </label>
        {:else}
          <label class="field">
            Certificate fingerprint (SHA-256)
            <input class="input mono" value={(getPath(remote, ['tls', 'client_cert_sha256']) as string) ?? ''} placeholder="Any certificate from the hub’s client CA naming the remote id" oninput={(e) => setRemote(['tls', 'client_cert_sha256'], e.currentTarget.value || undefined)} />
          </label>
        {/if}
        {#if (plugin?.configured_fields.length ?? 0) > 0}
          {@const endpoint = remote.configurator as Record<string, unknown> | undefined}
          {@const auth = endpoint?.auth as Record<string, unknown> | undefined}
          <fieldset class="endpoint">
            <legend>Configurator endpoint</legend>
            <label class="field">
              URL
              <input class="input" value={(endpoint?.url as string) ?? ''} placeholder="https://…/configure" oninput={(e) => {
                const url = e.currentTarget.value.trim();
                // No URL: no endpoint at all.
                if (url) setRemote(['configurator', 'url'], url);
                else setRemote(['configurator'], undefined);
              }} />
              <span class="hint">Where the remote side runs the plugin’s configurator (must be allowed by <code>[plugins] remote_configurator_urls</code>). Without one, set {plugin?.configured_fields.join(', ')} by hand.</span>
            </label>
            {#if endpoint?.url}
              <label class="field">
                The server authenticates with
                <select class="input" value={(auth?.type as string) ?? ''} onchange={(e) => {
                  const type = e.currentTarget.value;
                  setRemote(['configurator', 'auth'], type ? { type, ...(type === 'basic' ? { username: '' } : type === 'mtls' ? { cert: '', key: '' } : {}) } : undefined);
                }}>
                  <option value="">Nothing</option>
                  <option value="basic">A user name and password (basic)</option>
                  <option value="bearer">A bearer token</option>
                  <option value="mtls">A client certificate (mTLS; https only)</option>
                </select>
              </label>
              {#if auth?.type === 'basic'}
                <div class="row">
                  <label class="field grow">User name<input class="input" value={(auth.username as string) ?? ''} oninput={(e) => setRemote(['configurator', 'auth', 'username'], e.currentTarget.value)} /></label>
                  <label class="field grow">Password<input class="input" type="password" autocomplete="new-password" placeholder="Empty: keep the stored one" oninput={(e) => setRemote(['configurator', 'auth', 'password'], e.currentTarget.value || undefined)} /></label>
                </div>
              {:else if auth?.type === 'bearer'}
                <label class="field">Token<input class="input" type="password" autocomplete="new-password" placeholder="Empty: keep the stored one" oninput={(e) => setRemote(['configurator', 'auth', 'token'], e.currentTarget.value || undefined)} /></label>
              {:else if auth?.type === 'mtls'}
                <div class="row">
                  {#each [['cert', 'Certificate (PEM)'], ['key', 'Key (PEM)']] as [part, label] (part)}
                    <label class="field grow">
                      {label}
                      <select class="input" value={(auth[part] as string) ?? ''} onchange={(e) => setRemote(['configurator', 'auth', part], e.currentTarget.value)}>
                        <option value="">Pick an uploaded file</option>
                        {#each uploads as u (u.name)}<option value={u.name}>{u.name}</option>{/each}
                      </select>
                    </label>
                  {/each}
                </div>
              {/if}
              <label class="field">
                The endpoint’s CA
                <select class="input" value={(endpoint.ca as string) ?? ''} onchange={(e) => setRemote(['configurator', 'ca'], e.currentTarget.value || undefined)}>
                  <option value="">The bundled public roots</option>
                  {#each uploads as u (u.name)}<option value={u.name}>{u.name}</option>{/each}
                </select>
                <span class="hint">Files come from the node’s uploads (the Uploads tab).</span>
              </label>
              <label class="check">
                <input type="checkbox" checked={endpoint.send_secrets === true} onchange={(e) => setRemote(['configurator', 'send_secrets'], e.currentTarget.checked || undefined)} />
                Also send the node’s secret settings to the endpoint
              </label>
            {/if}
          </fieldset>
        {/if}
        {#each errors.remote as e, i (i)}<p class="error">{e}</p>{/each}
      </section>
    {/if}

    {#if isTunnel(node.plugin_id)}
      <details class="section" open>
        <summary><ChevronRight size={14} strokeWidth={2} />Tunnel</summary>
        <TunnelSettings pluginId={node.plugin_id} nodeId={node.id} {args} errors={fieldErrors} onchange={setArg} />
      </details>
    {:else if schema}
      {#each groups as group (`${group.advanced}:${group.group}`)}
        {@const body = group.fields}
        <details class="section" open={!group.advanced || body.some((f) => fieldErrors(f.key).length)}>
          <summary><ChevronRight size={14} strokeWidth={2} />{group.group ?? (group.advanced ? 'Advanced' : 'Settings')}</summary>
          <div class="fields">
            {#each body as field (field.key)}
              {#if field.key === graphField}
                <div class="field">
                  <span>{labelOf(field.key, field.schema)}</span>
                  <span class="hint">Edited on the <button class="link" type="button" onclick={() => onopengraph?.()}>Graph</button> tab.</span>
                  {#each fieldErrors(field.key) as e, i (i)}<span class="error">{e}</span>{/each}
                </div>
              {:else if field.secret}
                {@const isSet = secrets[`/${field.key}`]}
                {@const edit = secretEdits[field.key]}
                <div class="field">
                  <span>{labelOf(field.key, field.schema)}{field.required ? ' *' : ''} <span class="badge">secret</span></span>
                  {#if edit !== undefined && edit !== null}
                    <div class="row">
                      <input class="input grow" type="password" autocomplete="new-password" value={edit} oninput={(e) => { secretEdits = { ...secretEdits, [field.key]: e.currentTarget.value }; touch(); }} />
                      <button class="btn ghost" type="button" onclick={() => { const { [field.key]: _, ...rest } = secretEdits; secretEdits = rest; }}>Keep</button>
                    </div>
                  {:else}
                    <div class="row">
                      <span class="badge {edit === null ? 'warn' : isSet ? 'ok' : ''}">{edit === null ? 'Will be cleared' : isSet ? 'Set' : 'Not set'}</span>
                      <button class="btn" type="button" onclick={() => { secretEdits = { ...secretEdits, [field.key]: '' }; touch(); }}>{isSet ? 'Replace' : 'Set'}</button>
                      {#if isSet && edit !== null}
                        <button class="btn ghost" type="button" onclick={() => { secretEdits = { ...secretEdits, [field.key]: null }; touch(); }}>Clear</button>
                      {/if}
                    </div>
                  {/if}
                  {#if field.schema.description}<span class="hint">{field.schema.description}</span>{/if}
                  {#each fieldErrors(field.key) as e, i (i)}<span class="error">{e}</span>{/each}
                </div>
              {:else if field.configured}
                <div class="field">
                  <span>{labelOf(field.key, field.schema)} <span class="badge accent">configured</span></span>
                  {#if args[field.key] !== undefined}
                    <pre class="preview">{preview(args[field.key])}</pre>
                  {:else}
                    <span class="muted small">Not set yet: the plugin’s configurator sets it when the node is saved.</span>
                  {/if}
                  <span class="hint">Set by the plugin’s configurator from the other settings.</span>
                  {#each fieldErrors(field.key) as e, i (i)}<span class="error">{e}</span>{/each}
                </div>
              {:else if field.uploadList}
                <div class="field">
                  <label for={`up-${field.key}`}>{labelOf(field.key, field.schema)}{field.required ? ' *' : ''} <span class="badge">files</span></label>
                  {#if namesOf(field.key).length}
                    <ul class="files">
                      {#each namesOf(field.key) as name (name)}
                        <li>
                          <span class="grow">{name}{#if !uploads.some((u) => u.name === name)} <span class="badge danger">missing</span>{/if}</span>
                          <button class="btn ghost icon" type="button" title="Remove" aria-label={`Remove ${name}`} onclick={() => setNames(field.key, namesOf(field.key).filter((n) => n !== name))}><X size={14} strokeWidth={1.75} /></button>
                        </li>
                      {/each}
                    </ul>
                  {/if}
                  <div class="row">
                    <select id={`up-${field.key}`} class="input grow" value="" onchange={(e) => { const name = e.currentTarget.value; e.currentTarget.value = ''; if (name) setNames(field.key, [...namesOf(field.key), name]); }}>
                      <option value="">Add an uploaded file</option>
                      {#each uploads.filter((u) => !namesOf(field.key).includes(u.name)) as upload (upload.name)}
                        <option value={upload.name}>{upload.name}</option>
                      {/each}
                    </select>
                    <label class="btn">
                      {uploading === field.key ? 'Uploading…' : 'Upload…'}
                      <input type="file" multiple hidden disabled={uploading !== null} onchange={(e) => uploadInto(field.key, e.currentTarget.files)} />
                    </label>
                  </div>
                  {#if field.schema.description}<span class="hint">{field.schema.description}</span>{/if}
                  {#each fieldErrors(field.key) as e, i (i)}<span class="error">{e}</span>{/each}
                </div>
              {:else if field.upload}
                <div class="field">
                  <label for={`up-${field.key}`}>{labelOf(field.key, field.schema)}{field.required ? ' *' : ''} <span class="badge">file</span></label>
                  <div class="row">
                    <select id={`up-${field.key}`} class="input grow" value={(args[field.key] as string) ?? ''} onchange={(e) => setArg(field.key, e.currentTarget.value || undefined)}>
                      <option value="">{field.required ? 'Pick an uploaded file' : 'None'}</option>
                      {#each uploads as upload (upload.name)}
                        <option value={upload.name}>{upload.name}</option>
                      {/each}
                      {#if typeof args[field.key] === 'string' && !uploads.some((u) => u.name === args[field.key])}
                        <option value={args[field.key] as string}>{args[field.key]} (missing)</option>
                      {/if}
                    </select>
                    <label class="btn">
                      {uploading === field.key ? 'Uploading…' : 'Upload…'}
                      <input type="file" hidden disabled={uploading !== null} onchange={(e) => uploadFor(field.key, e.currentTarget.files?.[0])} />
                    </label>
                  </div>
                  {#if field.schema.description}<span class="hint">{field.schema.description}</span>{/if}
                  {#each fieldErrors(field.key) as e, i (i)}<span class="error">{e}</span>{/each}
                </div>
              {:else}
                <SchemaField
                  root={schema}
                  schema={field.schema}
                  name={field.key}
                  value={args[field.key]}
                  required={field.required}
                  errors={fieldErrors(field.key)}
                  {codeScope}
                  {templateOf}
                  onchange={(v) => setArg(field.key, v)}
                />
                {#if prefilled.has(field.key)}
                  <span class="hint prefilled">Filled with the plugin’s template: edit it to fit, then save.</span>
                {/if}
              {/if}
            {/each}
          </div>
        </details>
      {/each}
      {#each [...errors.args.entries()].filter(([key]) => !schema?.properties?.[key]) as [key, list] (key)}
        {#each list as e, i (i)}<p class="error">{e}</p>{/each}
      {/each}
    {:else if plugin && !plugin.has_launch_args_schema}
      <p class="muted small">This plugin takes no settings.</p>
    {/if}

    {#if partitioned}
      <details class="section" open={!!partitionKey || !!partitionConstant || !!partitionTemplate || !!partitionLua || !!partitionRun}>
        <summary><ChevronRight size={14} strokeWidth={2} />Partition</summary>
        <div class="fields">
          <label class="field" title="What picks the slot of each trace it starts: fields of its events, one value for all of them (so they all go to one slot), a template or a Lua script.">
            Key
            <select class="input" bind:value={keyKind} onchange={touch}>
              <option value="fields">Fields of its events</option>
              <option value="constant">One value for all its events</option>
              <option value="template">A template</option>
              <option value="lua">A Lua script</option>
            </select>
          </label>
          {#if keyKind === 'template'}
            <label class="field" title="Jinja syntax with the event's fields as variables (and payload, the whole event): the rendered text is the key. Needs a server built with templates.">
              Key template
              <input class="input mono" bind:value={partitionTemplate} placeholder={'e.g. {{ site }}/{{ device.id }}'} maxlength="4096" oninput={touch} />
            </label>
          {:else if keyKind === 'lua'}
            <div class="field" title="The body of function(payload, meta): return the key, a string, a number or a boolean (nil: the empty key). A source keyed by Lua runs on one instance. Needs a server built with Lua.">
              Key script
              <CodeEditor value={partitionLua} language="lua" compact params={['payload', 'meta']} expandable title="Key script" onchange={(v) => { partitionLua = v; touch(); }} />
            </div>
          {:else if keyKind === 'fields'}
            <label class="field" title="Dot paths into the events it produces, separated by commas: the trace's key, whose hash picks its slot (one integer field: the number itself). Empty: its events stay on the instance that produced them.">
              Key fields
              <input class="input mono" bind:value={partitionKey} placeholder="e.g. device.id, site" oninput={touch} />
            </label>
          {:else}
            <label class="field" title="Every trace it starts gets this key, so all of them go to the slot its hash picks (up to 1024 bytes).">
              Constant key
              <input class="input mono" bind:value={partitionConstant} placeholder="e.g. orders" maxlength="1024" oninput={touch} />
            </label>
          {/if}
          {#if !cool}
          <label class="field" title="On every instance running the scene (each its share), or only on the one running slot 0 (one camera, one timer).">
            Runs on
            <select class="input" bind:value={partitionRun} onchange={touch}>
              <option value="">Default ({defaultRun})</option>
              <option value="every_host">Every instance running the scene</option>
              <option value="one_host">One instance (slot 0’s)</option>
            </select>
          </label>
          {/if}
        </div>
      </details>
    {/if}

    {#if cool && !isTunnel(node.plugin_id)}
      <details class="section" open={!!(replicaForm.min || replicaForm.max || replicaForm.target) || deliveryType !== 'shared'}>
        <summary><ChevronRight size={14} strokeWidth={2} />Replicas</summary>
        <div class="fields">
          <label class="field" title="How many replicas of this node run at least, at most one per instance.">
            Replicas
            <input class="input" inputmode="numeric" bind:value={replicaForm.min} placeholder={`Default (${sceneDefaults.replicas?.min ?? 1}, the scene’s)`} oninput={touch} />
          </label>
          <label class="field" title="Above the least: replicas are added while its backlog per replica is over the target, and taken away once it has stayed low ([cluster.autoscale]).">
            At most
            <input class="input" inputmode="numeric" bind:value={replicaForm.max} placeholder={sceneDefaults.replicas?.max ? `Default (${sceneDefaults.replicas.max}, the scene’s)` : 'Default (no scaling)'} oninput={touch} />
          </label>
          <label class="field" title="Events waiting in its queue per replica it aims at while scaling.">
            Target backlog
            <input class="input" inputmode="numeric" bind:value={replicaForm.target} placeholder={sceneDefaults.replicas?.target_backlog ? `Default (${sceneDefaults.replicas.target_backlog}, the scene’s)` : 'Default (the server’s)'} oninput={touch} />
          </label>
          {#each replicaCheck.problems as p, i (i)}<p class="error">{p}</p>{/each}
          {#if node.type !== 'SOURCE'}
            <label class="field" title="How its replicas share its queue.">
              Delivery
              <select class="input" bind:value={deliveryType} onchange={touch}>
                <option value="shared">Shared: each replica takes the next event</option>
                <option value="keyed">Keyed: a key’s events to one replica, in order</option>
                <option value="broadcast">Broadcast: every replica gets every event</option>
              </select>
            </label>
            {#if deliveryType === 'keyed'}
              <label class="field" title="Its events are split into this many partitions by their key; the partitions are spread over its replicas, each to one at a time. Changing it starts over where keys go.">
                Partitions
                <input class="input" inputmode="numeric" bind:value={deliveryPartitions} placeholder="Default (64)" oninput={touch} />
              </label>
              {#if partitionsProblem}<p class="error">{partitionsProblem}</p>{/if}
              <label class="field" title="Dot paths into the events it receives (after the edge's mapping), separated by commas. Empty: the key the event's source gave its trace, else its event id.">
                Key fields
                <input class="input mono" bind:value={deliveryKey} placeholder={otherKey ? 'Set through the API (kept)' : 'e.g. device.id'} oninput={touch} />
              </label>
            {/if}
          {/if}
        </div>
      </details>
    {/if}

    {#if sceneGroups.length}
      <details class="section" open={memberOf.length > 0}>
        <summary><ChevronRight size={14} strokeWidth={2} />Groups{memberOf.length ? ` (${memberOf.length})` : ''}</summary>
        <div class="fields">
          {#each sceneGroups as g (g.id)}
            <label class="check">
              <input type="checkbox" checked={memberOf.includes(g.id)} disabled={!isEditable(g)} onchange={(e) => toggleGroup(g.id, e.currentTarget.checked)} />
              <span class="mono">{g.id}</span>
              <span class="muted small">{familyLabel(g.family)}: {policySummary(g)}{isEditable(g) ? '' : ' (read-only)'}</span>
            </label>
          {/each}
          {#if groupNote}<p class="error">{groupNote}</p>{/if}
        </div>
      </details>
    {/if}

    {#if node.type !== 'SOURCE'}
      <details class="section" open={!!dedupKey || !!dedupTemplate || !!dedupLua}>
        <summary><ChevronRight size={14} strokeWidth={2} />Duplicates</summary>
        <div class="fields">
          <label class="field" title="Events with a key this node was given before aren't queued. The key is read from the event as the node receives it, after the edge's mapping. No key: off.">
            Drop events with the same
            <select class="input" bind:value={dedupKind} onchange={touch}>
              <option value="fields">Fields</option>
              <option value="template">Text from a template</option>
              <option value="lua">Result of a Lua script</option>
            </select>
          </label>
          {#if dedupKind === 'template'}
            <label class="field" title="Jinja syntax with the event's fields as variables (and payload, the whole event). An empty text: the event isn't checked. Needs a server built with templates.">
              Key template
              <input class="input mono" bind:value={dedupTemplate} placeholder={'e.g. {{ site }}/{{ order.id }}'} maxlength="4096" oninput={touch} />
            </label>
          {:else if dedupKind === 'lua'}
            <div class="field" title="The body of function(payload, meta): return the key. nil or an empty text: the event isn't checked. Needs a server built with Lua.">
              Key script
              <CodeEditor value={dedupLua} language="lua" compact params={['payload', 'meta']} expandable title="Key script" onchange={(v) => { dedupLua = v; touch(); }} />
            </div>
          {:else}
            <label class="field" title="Dot paths into the events it receives, separated by commas. An event with none of them isn't checked. Empty: off.">
              Key fields
              <input class="input mono" bind:value={dedupKey} placeholder="Off (e.g. order.id)" oninput={touch} />
            </label>
          {/if}
          <label class="field" title="How long a key is remembered from when it was first seen: 1s to 30d.">
            Within
            <input class="input" bind:value={dedupWindow} placeholder="Default (1h)" oninput={touch} />
          </label>
          <label class="field" title="Keys remembered at most; the oldest go first, also within the time.">
            Keys at most
            <input class="input" type="number" min="1" max="10000000" value={dedupMaxKeys} placeholder="Default (100000)" oninput={(e) => { dedupMaxKeys = e.currentTarget.value; touch(); }} />
          </label>
          <label class="check" title="Off: the keys are in memory, and forgotten when the scene stops, the server restarts or the scene moves to another instance.">
            <input type="checkbox" bind:checked={dedupStore} onchange={touch} />
            <span>Keep the keys in the node’s queue store</span>
          </label>
        </div>
      </details>
    {/if}

    <details class="section" open={errors.runtime.length > 0}>
      <summary><ChevronRight size={14} strokeWidth={2} />Run-time (queue, delivery, restarts)</summary>
      <div class="fields grid">
        {#each runtimeFields as f (f.path.join('.'))}
          {@const value = getPath(runtime, f.path)}
          <label class="field">
            {f.label}
            {#if f.type === 'number'}
              <input class="input" type="number" min={f.path[0] === 'max_restarts' ? -1 : 0} step={'step' in f ? (f.step as string) : undefined} placeholder={defaultLabel(f.path, f.unit)} value={typeof value === 'number' ? value : ''} oninput={(e) => setRuntime(f.path, e.currentTarget.value === '' ? undefined : Number(e.currentTarget.value))} />
            {:else if f.type === 'store'}
              <select class="input" value={(value as string) ?? ''} onchange={(e) => setRuntime(f.path, e.currentTarget.value || undefined)}>
                <option value="">{defaultLabel(f.path)}</option>
                {#each stores.filter((st) => fits(ROLE_OF[f.path.join('.')] ?? 'durable', st.backend)) as store (store.name)}
                  <option value={store.name}>{store.name} ({store.backend})</option>
                {/each}
                {#if typeof value === 'string' && !stores.some((s) => s.name === value)}
                  <option value={value}>{value} (not on this server)</option>
                {/if}
              </select>
            {:else if f.type === 'when_full'}
              <select class="input" value={(value as string) ?? ''} onchange={(e) => setRuntime(f.path, e.currentTarget.value || undefined)}>
                <option value="">{defaultLabel(f.path)}</option>
                <option value="block">Block the producer</option>
                <option value="drop_newest">Drop the newest</option>
                <option value="drop_oldest">Drop the oldest</option>
              </select>
            {:else}
              <select class="input" value={value === undefined ? '' : String(value)} onchange={(e) => setRuntime(f.path, e.currentTarget.value === '' ? undefined : e.currentTarget.value === 'true')}>
                <option value="">{defaultLabel(f.path)}</option>
                <option value="true">On</option>
                <option value="false">Off</option>
              </select>
            {/if}
            {#if f.type === 'when_full' && whenFullByGraph}<span class="hint">On a cycle: drop the newest.</span>{/if}
            {#if f.hint}<span class="hint">{f.hint}</span>{/if}
            {#if f.path[0] === 'threads' && threads}<span class="hint">In effect (as saved): {threadsText(threads)}</span>{/if}
          </label>
        {/each}
      </div>
      {#each errors.runtime as e, i (i)}<p class="error">{e}</p>{/each}
    </details>
  </div>

  {#if saveWarnings.length}
    <div class="notice warn" role="status">
      {#each saveWarnings as w, i (i)}<p>{w}</p>{/each}
    </div>
  {/if}

  </fieldset>
  {#if !readonly}
  <div class="actions">
    {#if saveMessage}<span class="muted small">{saveMessage}</span>{/if}
    {#if dirty}<span class="muted small">Unsaved changes</span>{/if}
    <button class="btn primary" type="submit" disabled={saving || !dirty || (cool && (replicaCheck.problems.length > 0 || !!partitionsProblem))}>{saving ? 'Saving…' : 'Save to draft'}</button>
  </div>
  {/if}
</form>

<style>
  .link {
    padding: 0;
    border: 0;
    background: none;
    color: var(--accent);
    font: inherit;
    cursor: pointer;
  }

  /* Fills the modal's tab area: the fields scroll, the actions stay below. */
  .settings {
    display: flex;
    flex: 1;
    flex-direction: column;
    min-height: 0;
  }

  .scroll {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: var(--space-3);
    min-height: 0;
    overflow-y: auto;
    /* Room for focus rings and the scrollbar, without shifting the fields. */
    margin: 0 calc(-1 * var(--space-2));
    padding: var(--space-1) var(--space-2) var(--space-3);
  }

  .prefilled {
    margin-top: calc(-1 * var(--space-2));
  }

  .row {
    display: flex;
    align-items: flex-end;
    gap: var(--space-2);
  }

  .grow {
    flex: 1;
    min-width: 0;
  }

  .files {
    display: flex;
    flex-direction: column;
    margin: 0;
    padding: 0;
    list-style: none;
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  .files li {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-1) var(--space-1) var(--space-1) var(--space-2);
    font-size: var(--text-sm);
  }

  .files li + li {
    border-top: 1px solid var(--border);
  }

  section {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: var(--space-3);
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  h3 {
    margin: 0;
    font-size: var(--text-sm);
  }

  .section {
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  summary {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    padding: var(--space-2) var(--space-3);
    font-size: var(--text-sm);
    font-weight: 600;
    cursor: pointer;
    list-style: none;
  }

  summary::-webkit-details-marker {
    display: none;
  }

  summary :global(svg) {
    transition: transform var(--dur-fast) var(--ease);
  }

  details[open] > summary :global(svg) {
    transform: rotate(90deg);
  }

  .fields {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: 0 var(--space-3) var(--space-3);
  }

  .fields.grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(200px, 1fr));
  }

  .hint {
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-weight: 400;
  }

  .error {
    margin: 0;
    color: var(--danger);
    font-size: var(--text-xs);
    font-weight: 400;
  }

  .small {
    font-size: var(--text-sm);
  }

  .preview {
    max-height: 160px;
    margin: 0;
    padding: var(--space-2);
    overflow: auto;
    border-radius: var(--radius-sm);
    background: var(--surface-2);
    font-size: var(--text-xs);
  }

  .endpoint {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    margin: 0;
    padding: var(--space-3);
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  .endpoint legend {
    padding: 0 var(--space-1);
    font-size: var(--text-sm);
    font-weight: 500;
  }

  .token {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-1) var(--space-2);
    border-radius: var(--radius-sm);
    background: var(--warn-soft);
  }

  .token code {
    flex: 1;
    overflow-wrap: anywhere;
  }

  .actions {
    display: flex;
    flex: none;
    align-items: center;
    justify-content: flex-end;
    gap: var(--space-3);
    padding-top: var(--space-3);
    border-top: 1px solid var(--border);
  }

  ul {
    margin: 0;
    padding-left: var(--space-4);
  }
</style>
