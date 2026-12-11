{{/*
SPDX-License-Identifier: AGPL-3.0-only
Copyright (C) 2026 croit GmbH
*/}}

{{- define "aiplane.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "aiplane.fullname" -}}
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

{{- define "aiplane.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "aiplane.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "aiplane.selectorLabels" -}}
app.kubernetes.io/name: {{ include "aiplane.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "aiplane.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "aiplane.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/*
Name of the Secret holding AIPLANE_SESSION_KEY — either the one the operator
brought, or the one this chart manages.
*/}}
{{- define "aiplane.sessionSecretName" -}}
{{- if .Values.sessionKey.existingSecret -}}
{{- .Values.sessionKey.existingSecret -}}
{{- else -}}
{{- printf "%s-session" (include "aiplane.fullname" .) -}}
{{- end -}}
{{- end -}}

{{/*
The session key itself, for the Secret this chart renders.

The gateway hex-decodes it and refuses to boot unless it is exactly 64 hex
chars / 32 bytes (`load_session_secret` in the binary), so a generated key is
the sha256 of a random string — sprig has no hex generator, and that is
precisely 64 lowercase hex chars.

Precedence: an explicit value wins; otherwise we re-read the key already in the
cluster so an upgrade never rotates it; only a genuinely fresh install
generates one. `lookup` returns an empty map when there is no cluster to ask
(`helm template`, `--dry-run`), which is exactly the GitOps trap called out in
values.yaml — hence the guard in secret.yaml that refuses to render a random
key when autoGenerate is off.
*/}}
{{- define "aiplane.sessionKey" -}}
{{- if .Values.sessionKey.value -}}
{{- if not (regexMatch "^[0-9a-fA-F]{64}$" .Values.sessionKey.value) -}}
{{- fail "sessionKey.value must be 64 hex chars (32 bytes) — generate one with `openssl rand -hex 32`" -}}
{{- end -}}
{{- .Values.sessionKey.value -}}
{{- else -}}
{{- $name := printf "%s-session" (include "aiplane.fullname" .) -}}
{{- $existing := lookup "v1" "Secret" .Release.Namespace $name -}}
{{- $data := (($existing | default dict).data) | default dict -}}
{{- if index $data "AIPLANE_SESSION_KEY" -}}
{{- index $data "AIPLANE_SESSION_KEY" | b64dec -}}
{{- else if index $data "GATEWAY_SESSION_KEY" -}}
{{- fail (printf "Secret %s holds the session key under GATEWAY_SESSION_KEY, which AIplane no longer reads, and a new random key would make every stored secret unreadable. Copy the value to a key named AIPLANE_SESSION_KEY in that Secret, or set sessionKey.existingSecretKey=GATEWAY_SESSION_KEY." $name) -}}
{{- else -}}
{{- randAlphaNum 64 | sha256sum -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Which key inside the session Secret holds the value.

The chart's own Secret uses `AIPLANE_SESSION_KEY`. An operator who brought their
own Secret names the key with `sessionKey.existingSecretKey`, because `lookup`
cannot be trusted to answer during `helm template` or a GitOps dry run.
*/}}
{{- define "aiplane.sessionSecretKey" -}}
{{- .Values.sessionKey.existingSecretKey | default "AIPLANE_SESSION_KEY" -}}
{{- end -}}

{{/*
Public URL: what the operator set, else the ingress host, else empty (the setup
wizard then derives it from the request).
*/}}
{{- define "aiplane.publicUrl" -}}
{{- if .Values.publicUrl -}}
{{- .Values.publicUrl -}}
{{- else if and .Values.ingress.enabled .Values.ingress.host -}}
{{- printf "%s://%s" (ternary "https" "http" .Values.ingress.tls.enabled) .Values.ingress.host -}}
{{- end -}}
{{- end -}}

{{/*
Which tag the images that ship with this chart (the gateway and the OCR
sidecar) are pulled by.

Three cases, in order:

  * an explicit `image.tag` always wins;
  * a chart installed from a git checkout has `appVersion: latest` and follows
    the `:latest` images — that IS the rolling channel for an unreleased state;
  * a released chart follows `:production` (the moving "latest official
    release" pointer) while auto-updates are on, and pins `v<appVersion>` — the
    images built from this chart's own commit — when they are off.

So the default is "stay current", and pinning is one value away.
*/}}
{{- define "aiplane.imageTag" -}}
{{- if .Values.image.tag -}}
{{ .Values.image.tag }}
{{- else -}}
{{ include "aiplane.channelTag" . }}
{{- end -}}
{{- end -}}

{{/*
The channel tag alone, without the gateway's own `image.tag` override: what the
other images built from this repository (the sandbox runner) follow when they
are not pinned themselves. Pinning the gateway to one digest must not hand that
digest to a different image.
*/}}
{{- define "aiplane.channelTag" -}}
{{- if not (regexMatch "^[0-9]" .Chart.AppVersion) -}}
{{ .Chart.AppVersion }}
{{- else if .Values.autoUpdate.enabled -}}
production
{{- else -}}
v{{ .Chart.AppVersion }}
{{- end -}}
{{- end -}}

{{/*
Pull policy. A moving tag is worthless with `IfNotPresent` — the node would
keep serving whatever it cached the first time — so the two decisions are made
together rather than left to line up by hand.
*/}}
{{- define "aiplane.imagePullPolicy" -}}
{{- if .Values.image.pullPolicy -}}
{{ .Values.image.pullPolicy }}
{{- else if regexMatch "^(latest|production)$" (include "aiplane.imageTag" .) -}}
Always
{{- else -}}
IfNotPresent
{{- end -}}
{{- end -}}

{{/*
Pull policy for a given tag, by the same rule as the gateway's.
*/}}
{{- define "aiplane.pullPolicyFor" -}}
{{- if regexMatch "^(latest|production)$" . -}}
Always
{{- else -}}
IfNotPresent
{{- end -}}
{{- end -}}

{{/*
Bundled S3 (SeaweedFS). Its credentials are generated on first install and read
back on every upgrade, like the session key, so the store and the gateway keep
agreeing. They never leave the pod: the store listens on loopback only.
*/}}
{{- define "aiplane.s3SecretName" -}}
{{- printf "%s-s3" (include "aiplane.fullname" .) -}}
{{- end -}}

{{- define "aiplane.s3Credentials" -}}
{{- /* Generated once per render and cached: the Secret, the store's identity
file and the gateway's settings all include this, and must get one pair. */ -}}
{{- if not (hasKey .Values "__s3Credentials") -}}
{{- $given := .Values.s3.bundled -}}
{{- if or $given.accessKey $given.secretKey -}}
{{- if not (and $given.accessKey $given.secretKey) -}}
{{- fail "s3.bundled: set both accessKey and secretKey, or neither" -}}
{{- end -}}
{{- $_ := set .Values "__s3Credentials" (dict "accessKey" $given.accessKey "secretKey" $given.secretKey) -}}
{{- end -}}
{{- end -}}
{{- if not (hasKey .Values "__s3Credentials") -}}
{{- $existing := lookup "v1" "Secret" .Release.Namespace (include "aiplane.s3SecretName" .) -}}
{{- $data := (($existing | default dict).data) | default dict -}}
{{- $pair := dict -}}
{{- if and (index $data "accessKey") (index $data "secretKey") -}}
{{- $pair = dict "accessKey" (index $data "accessKey" | b64dec) "secretKey" (index $data "secretKey" | b64dec) -}}
{{- else -}}
{{- $pair = dict "accessKey" (printf "aiplane%s" (randAlphaNum 13 | lower)) "secretKey" (randAlphaNum 40) -}}
{{- end -}}
{{- $_ := set .Values "__s3Credentials" $pair -}}
{{- end -}}
{{- index .Values "__s3Credentials" | toJson -}}
{{- end -}}

{{/*
Agent environments: names shared by the runner, its Service, the worker pool
and the settings that point the gateway at them.
*/}}
{{- define "aiplane.runnerName" -}}
{{- printf "%s-sandbox-runner" (include "aiplane.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "aiplane.runnerServiceAccountName" -}}
{{- .Values.environments.runner.serviceAccountName | default (include "aiplane.runnerName" .) -}}
{{- end -}}

{{- define "aiplane.workerPoolName" -}}
{{- .Values.environments.workerPool.name | default (include "aiplane.fullname" .) -}}
{{- end -}}

{{- define "aiplane.runnerSelectorLabels" -}}
app.kubernetes.io/name: {{ include "aiplane.name" . }}-sandbox-runner
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "aiplane.runnerUrl" -}}
{{- printf "http://%s.%s.svc:9000" (include "aiplane.runnerName" .) .Release.Namespace -}}
{{- end -}}

{{/*
The image every agent environment runs. The runner only accepts it pinned by
digest. A published chart carries the digest of the image built from its own
commit in `environment-image.digest` (CI writes it); a chart from a git
checkout has none, so the operator names the image there.
*/}}
{{- define "aiplane.environmentImage" -}}
{{- $env := .Values.environments.environment -}}
{{- if $env.image -}}
{{- $env.image -}}
{{- else -}}
{{- $digest := .Files.Get "environment-image.digest" | trim -}}
{{- if not $digest -}}
{{- fail "environments.environment.image is required: this chart was not published by CI, so it does not know the digest of the environment image. Set it to ghcr.io/croit/aiplane-sandbox@sha256:<digest>." -}}
{{- end -}}
{{- printf "%s@%s" $env.repository $digest -}}
{{- end -}}
{{- end -}}

{{/*
Settings the gateway applies at startup (AIPLANE_INITIAL_SETTINGS_FILE): what
the bundled components need, then the operator's own `settings`, which win.
The gateway writes a value once and again only when the deployment changes it,
so an admin's later edit in /admin/settings is never overwritten.
*/}}
{{- define "aiplane.initialSettings" -}}
{{- $out := dict -}}
{{- if eq .Values.s3.mode "bundled" -}}
{{- $creds := include "aiplane.s3Credentials" . | fromJson -}}
{{- $_ := set $out "chat.s3.enabled" "true" -}}
{{- $_ := set $out "chat.s3.endpoint" (printf "http://127.0.0.1:%v" .Values.s3.bundled.port) -}}
{{- $_ := set $out "chat.s3.region" "us-east-1" -}}
{{- $_ := set $out "chat.s3.bucket" .Values.s3.bundled.bucket -}}
{{- $_ := set $out "chat.s3.access_key" $creds.accessKey -}}
{{- $_ := set $out "chat.s3.secret_key" $creds.secretKey -}}
{{- else if eq .Values.s3.mode "external" -}}
{{- $e := .Values.s3.external -}}
{{- if not (and $e.endpoint $e.bucket $e.accessKey $e.secretKey) -}}
{{- fail "s3.mode=external needs s3.external.endpoint, bucket, accessKey and secretKey" -}}
{{- end -}}
{{- $_ := set $out "chat.s3.enabled" "true" -}}
{{- $_ := set $out "chat.s3.endpoint" $e.endpoint -}}
{{- $_ := set $out "chat.s3.region" ($e.region | default "us-east-1") -}}
{{- $_ := set $out "chat.s3.bucket" $e.bucket -}}
{{- with $e.keyPrefix }}{{ $_ := set $out "chat.s3.key_prefix" . }}{{ end -}}
{{- $_ := set $out "chat.s3.access_key" $e.accessKey -}}
{{- $_ := set $out "chat.s3.secret_key" $e.secretKey -}}
{{- else if eq .Values.s3.mode "disabled" -}}
{{- /* Off, so a store the chart configured before is not still in use. An
operator's own S3 configuration is not touched: see `seed`. */ -}}
{{- $_ := set $out "chat.s3.enabled" "false" -}}
{{- else -}}
{{- fail "s3.mode must be bundled, external or disabled" -}}
{{- end -}}
{{- if .Values.environments.enabled -}}
{{- $_ := set $out "sandbox.enabled" "true" -}}
{{- $_ := set $out "sandbox.runner_url" (include "aiplane.runnerUrl" .) -}}
{{- else -}}
{{- $_ := set $out "sandbox.enabled" "false" -}}
{{- end -}}
{{- range $key, $value := .Values.settings -}}
{{- $kind := kindOf $value -}}
{{- if eq $kind "map" -}}
{{- fail (printf "settings.%s is a map. Setting keys contain dots: in a values file write the key as one (sandbox.timeout_secs: 300); with --set, escape the dots (settings.sandbox\\.timeout_secs=300)." $key) -}}
{{- else if eq $kind "slice" -}}
{{- $_ := set $out $key (join "," $value) -}}
{{- else if and (eq $kind "float64") (eq (float64 (int64 $value)) $value) -}}
{{- /* Helm reads every number as a float, which toString writes as 1e+06. */ -}}
{{- $_ := set $out $key (int64 $value | toString) -}}
{{- else -}}
{{- $_ := set $out $key (toString $value) -}}
{{- end -}}
{{- end -}}
{{- $out | toJson -}}
{{- end -}}
