{{- define "flwrs.fullname" -}}
{{- if contains .Chart.Name .Release.Name -}}
{{- .Release.Name | trunc 50 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 50 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "flwrs.selector" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "flwrs.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{ include "flwrs.selector" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "flwrs.secretName" -}}
{{- .Values.existingSecret | default (include "flwrs.fullname" .) -}}
{{- end -}}

{{- define "flwrs.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- .Values.serviceAccount.name | default (include "flwrs.fullname" .) -}}
{{- else -}}
{{- .Values.serviceAccount.name | default "default" -}}
{{- end -}}
{{- end -}}

{{- define "flwrs.image" -}}
{{- $flavour := .Values.image.flavour | default (ternary "cluster" "single" .Values.cluster.enabled) -}}
{{- printf "%s:%s" .Values.image.repository (.Values.image.tag | default (printf "%s-%s" .Chart.AppVersion $flavour)) -}}
{{- end -}}

{{/* A table as TOML: (list <path> <map>). Helm's toToml writes every number of
     the values as a float (8080.0), which the server refuses; JSON's scalars and
     arrays of scalars are TOML as they are. */}}
{{- define "flwrs.toml" -}}
{{- $path := index . 0 -}}
{{- $table := index . 1 -}}
{{- range $key, $value := $table }}
{{- if and (not (kindIs "map" $value)) (not (kindIs "invalid" $value)) }}
{{ include "flwrs.tomlKey" $key }} = {{ include "flwrs.tomlValue" $value }}
{{- end }}
{{- end }}
{{- range $key, $value := $table }}
{{- if kindIs "map" $value }}
{{- $bare := include "flwrs.tomlKey" $key }}
{{- $name := ternary $bare (printf "%s.%s" $path $bare) (eq $path "") }}
{{- $own := false }}
{{- range $value }}{{ if not (kindIs "map" .) }}{{ $own = true }}{{ end }}{{ end }}
{{- if or $own (not $value) }}

[{{ $name }}]
{{- end }}
{{- include "flwrs.toml" (list $name $value) }}
{{- end }}
{{- end }}
{{- end -}}

{{- define "flwrs.tomlKey" -}}
{{- if regexMatch "^[A-Za-z0-9_-]+$" . -}}{{ . }}{{- else -}}{{ toJson . }}{{- end -}}
{{- end -}}

{{/* A value on one line; a table inside an array as an inline table. */}}
{{- define "flwrs.tomlValue" -}}
{{- if kindIs "map" . -}}
{{- $parts := list -}}
{{- range $key, $value := . -}}
{{- if not (kindIs "invalid" $value) -}}
{{- $parts = append $parts (printf "%s = %s" (include "flwrs.tomlKey" $key) (include "flwrs.tomlValue" $value)) -}}
{{- end -}}
{{- end -}}
{ {{ join ", " $parts }} }
{{- else if kindIs "slice" . -}}
{{- $parts := list -}}
{{- range . -}}{{- $parts = append $parts (include "flwrs.tomlValue" .) -}}{{- end -}}
[{{ join ", " $parts }}]
{{- else -}}
{{- toJson . -}}
{{- end -}}
{{- end -}}

{{/* What the chart itself sets in config.toml. */}}
{{- define "flwrs.config" -}}
http:
  host: 0.0.0.0
  port: 8080
logging:
  format: PLAIN
  level: INFO
  sinks:
    - sink_type: CONSOLE
{{- if not .Values.cluster.enabled }}
db:
  main:
    filename: /data/main.db
{{- end }}
hub:
  host: 0.0.0.0
  port: 7400
plugins:
  dir: /data/plugins
  state_dir: /data/state
  install_dir: /opt/flwrs/plugins
  allow_upload: true
director:
  spool_dir: /data/scenes
  nodes_dir: /data/nodes
  files_dir: /data/files
blobs:
  dir: /data/blobs
capabilities:
  probes_dir: /opt/flwrs/probes
{{- if .Values.metrics.enabled }}
telemetry:
  prometheus:
    token_file: /etc/flwrs/secrets/metrics-token
{{- end }}
{{- if .Values.cluster.enabled }}
cluster:
  enabled: true
  labels_file: /etc/flwrs/podinfo/labels
  internal:
    host: 0.0.0.0
    port: 7402
  remote_plugins:
    redirect: false
{{- end }}
{{- end -}}
