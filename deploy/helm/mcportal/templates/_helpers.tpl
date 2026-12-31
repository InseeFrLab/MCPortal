{{- define "mcportal.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* Prefix of the resource names, 63 characters at most (Service name limit). */}}
{{- define "mcportal.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
A Deployment's selector is immutable: only stable labels here. `component` keeps this selector
disjoint from the one of any other workload added to the chart.
*/}}
{{- define "mcportal.selectorLabels" -}}
app.kubernetes.io/name: {{ include "mcportal.name" . | quote }}
app.kubernetes.io/instance: {{ .Release.Name | quote }}
app.kubernetes.io/component: gateway
{{- end -}}

{{- define "mcportal.labels" -}}
{{ include "mcportal.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end -}}

{{/*
Reads a registry key, or `default` when the key or one of its parents is absent or null.
Unlike sprig's `default`, an explicit `false` or `0` is kept.
Arguments: dict "registry" … "path" (list "gateway" …) "default" …
*/}}
{{- define "mcportal.registryValue" -}}
{{- $value := .registry -}}
{{- range .path -}}
{{- if kindIs "map" $value -}}
{{- $value = index $value . -}}
{{- else -}}
{{- $value = $.missing -}}
{{- end -}}
{{- end -}}
{{- if kindIs "invalid" $value -}}{{- .default -}}{{- else -}}{{- $value -}}{{- end -}}
{{- end -}}

{{- define "mcportal.mcpPath" -}}
{{- include "mcportal.registryValue" (dict "registry" .Values.registry "path" (list "gateway" "http" "path") "default" "/mcp") -}}
{{- end -}}

{{- define "mcportal.healthPath" -}}
{{- include "mcportal.registryValue" (dict "registry" .Values.registry "path" (list "gateway" "health" "path") "default" "/health") -}}
{{- end -}}

{{/* "true" or "false" (a string: compare it with `eq`). */}}
{{- define "mcportal.metricsEnabled" -}}
{{- include "mcportal.registryValue" (dict "registry" .Values.registry "path" (list "gateway" "metrics" "prometheus" "enabled") "default" true) -}}
{{- end -}}

{{- define "mcportal.metricsPort" -}}
{{- include "mcportal.registryValue" (dict "registry" .Values.registry "path" (list "gateway" "metrics" "prometheus" "port") "default" 9090) | int -}}
{{- end -}}

{{/*
Longest upstream call, in whole seconds: largest `timeout` of the enabled servers. The defaults
(enabled, 30 s) are those of src/config.rs. 30 when no server is enabled.
*/}}
{{- define "mcportal.maxCallSeconds" -}}
{{- $max := 0 -}}
{{- range .Values.registry.servers -}}
{{- $enabled := index . "enabled" -}}
{{- if or (kindIs "invalid" $enabled) $enabled -}}
{{- $timeout := index . "timeout" -}}
{{- if kindIs "invalid" $timeout -}}{{- $timeout = 30 -}}{{- end -}}
{{- $max = max $max (ceil $timeout | int) -}}
{{- end -}}
{{- end -}}
{{- if eq (int $max) 0 -}}{{- $max = 30 -}}{{- end -}}
{{- $max -}}
{{- end -}}

{{/* registry.yaml as mounted in the pod. Works on a copy: .Values is never modified. */}}
{{- define "mcportal.registry" -}}
{{- $registry := deepCopy .Values.registry -}}
{{- $gateway := $registry.gateway -}}
{{- $http := $gateway.http | default dict -}}
{{- $_ := set $http "bind" "0.0.0.0:8000" -}}
{{- $_ := set $gateway "http" $http -}}
{{- if .Values.guide -}}
{{- $catalog := $gateway.catalog | default dict -}}
{{- $_ := set $catalog "guide_path" "guide.md" -}}
{{- $_ := set $gateway "catalog" $catalog -}}
{{- end -}}
{{- toYaml $registry -}}
{{- end -}}
