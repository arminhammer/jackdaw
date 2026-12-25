{{- define "jackdaw.name" -}}
{{- .Chart.Name | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/* Release name, with the chart name unless it already has it. Short enough for the suffixes added to it. */}}
{{- define "jackdaw.fullname" -}}
{{- if contains .Chart.Name .Release.Name }}
{{- .Release.Name | trunc 50 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 50 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "jackdaw.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
app.kubernetes.io/name: {{ include "jackdaw.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "jackdaw.selector" -}}
app.kubernetes.io/name: {{ include "jackdaw.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "jackdaw.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "jackdaw.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/* The name of the Secret that holds the database URL, and the key of the URL in it. */}}
{{- define "jackdaw.databaseSecretName" -}}
{{- if .Values.database.existingSecret }}{{ .Values.database.existingSecret }}{{ else }}{{ include "jackdaw.fullname" . }}-database{{ end }}
{{- end }}

{{- define "jackdaw.databaseSecretKey" -}}
{{- if .Values.database.existingSecret }}{{ .Values.database.secretKey }}{{ else }}url{{ end }}
{{- end }}

{{/* The Secret and key that hold the database URL. Fails unless exactly one source of it is set. */}}
{{- define "jackdaw.databaseEnv" -}}
{{- $sources := 0 }}
{{- range list .Values.database.url .Values.database.existingSecret .Values.postgresql.enabled }}
{{- if . }}{{ $sources = add1 $sources }}{{ end }}
{{- end }}
{{- if ne (int $sources) 1 }}
{{- fail "set exactly one of database.url, database.existingSecret and postgresql.enabled" }}
{{- end }}
- name: DATABASE_URL
  valueFrom:
    secretKeyRef:
      {{- if .Values.database.existingSecret }}
      name: {{ .Values.database.existingSecret }}
      key: {{ .Values.database.secretKey }}
      {{- else }}
      name: {{ include "jackdaw.fullname" . }}-database
      key: url
      {{- end }}
{{- end }}

{{/* The bundled database's password: the one set, the one of an earlier install, or a new one. */}}
{{- define "jackdaw.postgresPassword" -}}
{{- $existing := lookup "v1" "Secret" .Release.Namespace (printf "%s-database" (include "jackdaw.fullname" .)) }}
{{- if .Values.postgresql.password }}
{{- .Values.postgresql.password }}
{{- else if and $existing $existing.data (hasKey $existing.data "password") }}
{{- index $existing.data "password" | b64dec }}
{{- else }}
{{- randAlphaNum 32 }}
{{- end }}
{{- end }}

{{/* While the bundled database starts, wait for it instead of crashing. */}}
{{- define "jackdaw.waitForPostgres" -}}
- name: wait-for-postgres
  image: {{ .Values.postgresql.image }}
  command: [sh, -c, 'until pg_isready -h {{ include "jackdaw.fullname" . }}-postgresql -U jackdaw; do sleep 2; done']
  # Its own user, since a worker's pod sets none and the image would run as root.
  securityContext:
    runAsNonRoot: true
    runAsUser: 65532
    runAsGroup: 65532
    {{- toYaml .Values.securityContext | nindent 4 }}
{{- end }}

{{/* The Secret that holds the serving certificate: tls.crt, tls.key and the CA that signed it, ca.crt. */}}
{{- define "jackdaw.tlsSecretName" -}}
{{ include "jackdaw.fullname" . }}-tls
{{- end }}

{{/* The DNS names of the Service, as a JSON list: what the kube-apiserver and the other pods connect to. */}}
{{- define "jackdaw.serviceHosts" -}}
{{- $name := include "jackdaw.fullname" . -}}
{{- list $name (printf "%s.%s" $name .Release.Namespace) (printf "%s.%s.svc" $name .Release.Namespace) (printf "%s.%s.svc.cluster.local" $name .Release.Namespace) | toJson -}}
{{- end }}

{{/* The APIService that makes the WorkflowRun API part of the cluster's API. Given `root` and `caBundle` (base64; empty
     when cert-manager injects it). */}}
{{- define "jackdaw.apiService" -}}
{{- $root := .root -}}
apiVersion: apiregistration.k8s.io/v1
kind: APIService
metadata:
  name: v1alpha1.runs.jackdaw.dev
  labels:
    {{- include "jackdaw.labels" $root | nindent 4 }}
  {{- if $root.Values.tls.certManager.enabled }}
  annotations:
    cert-manager.io/inject-ca-from: {{ $root.Release.Namespace }}/{{ include "jackdaw.tlsSecretName" $root }}
  {{- end }}
spec:
  group: runs.jackdaw.dev
  version: v1alpha1
  groupPriorityMinimum: 1000
  versionPriority: 15
  service:
    name: {{ include "jackdaw.fullname" $root }}
    namespace: {{ $root.Release.Namespace }}
    port: {{ $root.Values.service.port }}
  {{- if .caBundle }}
  caBundle: {{ .caBundle }}
  {{- end }}
{{- end }}
