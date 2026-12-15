// This machine's capabilities (what plugin packages' targets are matched
// against) and the probes behind them: `/api/server/capabilities…` and
// `/api/probes…`. Probe changes need the admin token, as plugin changes do.

import { api } from './api';
import { withToken } from './plugins';

export interface Device {
  class: string;
  name: string;
  label?: string;
}

export interface Capabilities {
  os: string;
  arch: string;
  libc?: { name: string; version?: string };
  cpu_features?: string[];
  cores: number;
  libraries?: Record<string, string>;
  accelerators?: Record<string, string>;
  devices?: Device[];
  labels?: Record<string, string>;
}

export interface ProbeRun {
  /** `config`, `plugin <id>` or `upload`. */
  source: string;
  name: string;
  ok: boolean;
  error?: string;
  warnings?: string[];
  added?: string[];
  clashes?: string[];
  other?: Record<string, unknown>;
  run_time: number;
  duration_ms: number;
}

export interface Report {
  capabilities: Capabilities;
  /** Where each key beyond the machine's own came from (`libraries.zlib` → `config`, `probe upload: gst.sh`). */
  sources: Record<string, string>;
  probes: ProbeRun[];
  probe_time: number | null;
}

export interface ProbeSettings {
  allow_upload: boolean;
  max_bytes: number;
  admin_token_required: boolean;
}

export interface Probe {
  name: string;
  os?: string;
  arch?: string;
  sha256: string;
  size: number;
  create_time: number;
  update_time: number;
}

export const getCapabilities = () => api<Report>('/server/capabilities');
export const runProbes = () => api<Report>('/server/capabilities/probe', { method: 'POST' });
export const getProbeSettings = () => api<ProbeSettings>('/server/capabilities/settings');
export const listProbes = () => api<Probe[]>('/probes');

const byName = (name: string) => `/probes/${encodeURIComponent(name)}`;
export const probeContentUrl = (name: string) => `/api${byName(name)}/content`;

export function uploadProbe(name: string, file: Blob, os: string, arch: string) {
  const query = new URLSearchParams();
  if (os) query.set('os', os);
  if (arch) query.set('arch', arch);
  const q = query.toString() ? `?${query}` : '';
  return withToken((headers) =>
    api<Probe>(`${byName(name)}${q}`, {
      method: 'PUT',
      body: file,
      headers: { 'Content-Type': 'application/octet-stream', ...headers },
    }),
  );
}

export const deleteProbe = (name: string) =>
  withToken((headers) => api<null>(byName(name), { method: 'DELETE', headers }));

/** A name the server takes from a file's name: letters, digits, '.', '_', '-'; not starting with '.'. */
export function probeName(fileName: string): string {
  const cleaned = fileName.replace(/[^A-Za-z0-9._-]/g, '_').replace(/^\.+/, '');
  return cleaned.slice(0, 100);
}
