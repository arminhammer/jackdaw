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
