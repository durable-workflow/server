{{/*
Expand the name of the chart.
*/}}
{{- define "durable-workflow.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Create a default fully qualified app name. Truncated at 63 chars per DNS-1123.
*/}}
{{- define "durable-workflow.fullname" -}}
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

{{- define "durable-workflow.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Common labels applied to every resource.
*/}}
{{- define "durable-workflow.chartLabels" -}}
helm.sh/chart: {{ include "durable-workflow.chart" . }}
{{ include "durable-workflow.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: durable-workflow
{{- end -}}

{{- define "durable-workflow.labels" -}}
{{- with include "durable-workflow.userMetadata" (dict "maps" (list .Values.commonLabels) "chart" (list (include "durable-workflow.chartLabels" .) "app.kubernetes.io/component: chart")) }}
{{ . }}
{{- end }}
{{ include "durable-workflow.chartLabels" . }}
{{- end -}}

{{/*
Selector labels — stable across upgrades.
*/}}
{{- define "durable-workflow.selectorLabels" -}}
app.kubernetes.io/name: {{ include "durable-workflow.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/*
Component-scoped names. Pass a dict {"context": ., "component": "server"}.
*/}}
{{- define "durable-workflow.componentName" -}}
{{- $ctx := .context -}}
{{- printf "%s-%s" (include "durable-workflow.fullname" $ctx) .component | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "durable-workflow.componentLabels" -}}
{{- $ctx := .context -}}
{{ include "durable-workflow.labels" $ctx }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "durable-workflow.componentSelectorLabels" -}}
{{- $ctx := .context -}}
{{ include "durable-workflow.selectorLabels" $ctx }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{/*
Chart 6.0.0 runs only the native 3.x Server (server#1721). runtime may be
empty or "native"; "php" and anything else refuse to render. On an upgrade
with an empty runtime, the live server Deployment must carry the native
runtime marker, so helm upgrade never replaces a PHP 2.x release that has not
been taken over yet. An explicit runtime=native skips that lookup, for GitOps
renders that cannot see the live release.
*/}}
{{- define "durable-workflow.validateRuntime" -}}
{{- $runtime := toString (default "" .Values.runtime) -}}
{{- $notes := "See \"Chart 6.0.0\" in docs/UPGRADING.md in the chart and https://durable-workflow.github.io/docs/2.0/polyglot/server (durable-workflow/server#1721)." -}}
{{- if eq $runtime "php" -}}
{{- fail (printf "runtime php was removed in chart 6.0.0, which runs only the native 3.x Server. Move a PHP 2.x release to native with chart 5.x first (take over its database with the native image, then set runtime=native), then upgrade to chart 6.0.0 with runtime unset or set to native. %s" $notes) -}}
{{- else if and $runtime (ne $runtime "native") -}}
{{- fail (printf "runtime %q is not supported. Chart 6.0.0 runs only the native Server: leave runtime unset or set it to native. %s" $runtime $notes) -}}
{{- else if and (not $runtime) .Release.IsUpgrade -}}
{{- $server := lookup "apps/v1" "Deployment" .Release.Namespace (include "durable-workflow.serverDeploymentName" .) -}}
{{- if $server -}}
{{- $marker := default "" (get (default (dict) $server.metadata.annotations) "workflows.durable-workflow.dev/runtime") -}}
{{- if ne $marker "native" -}}
{{- fail (printf "Release %s runs the PHP 2.x Server: its Deployment %s has no native runtime marker. Chart 6.0.0 runs only the native Server and never replaces a PHP release on its own. Take over the PHP database with the native image using chart 5.x and set runtime=native there first, then upgrade to chart 6.0.0. %s" .Release.Name $server.metadata.name $notes) -}}
{{- end -}}
{{- else -}}
{{- fail (printf "Cannot confirm that release %s runs native because its server Deployment is not visible (for example under a client-side dry run). Set runtime=native explicitly once the release runs native. %s" .Release.Name $notes) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Image reference. Prefers digest over tag; tag falls back to .Chart.AppVersion.
The chart runs only native 3.x images: a 2.x tag names the retired PHP Server,
which has no native schema or maintenance loop, so it is refused.
*/}}
{{- define "durable-workflow.image" -}}
{{- $registry := .Values.image.registry | default "docker.io" -}}
{{- $repo := .Values.image.repository -}}
{{- if .Values.image.digest -}}
{{- printf "%s/%s@%s" $registry $repo .Values.image.digest -}}
{{- else -}}
{{- $tag := toString (.Values.image.tag | default .Chart.AppVersion) -}}
{{- if regexMatch "^v?[0-2](\\.|$)" $tag -}}
{{- fail (printf "image.tag %s selects the retired PHP 2.x Server. Chart 6.0.0 runs only the native Server: use a native 3.x tag. See \"Chart 6.0.0\" in docs/UPGRADING.md in the chart (durable-workflow/server#1721)." $tag) -}}
{{- end -}}
{{- printf "%s/%s:%s" $registry $repo $tag -}}
{{- end -}}
{{- end -}}

{{/*
ServiceAccount name resolver.
*/}}
{{- define "durable-workflow.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "durable-workflow.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/*
Resource names. Centralised so app code, hooks, and docs stay aligned.
*/}}
{{- define "durable-workflow.configMapName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "config") }}
{{- end -}}

{{- define "durable-workflow.appSecretName" -}}
{{- if .Values.auth.existingSecret -}}
{{- .Values.auth.existingSecret -}}
{{- else -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "app-secrets") }}
{{- end -}}
{{- end -}}

{{- define "durable-workflow.databaseSecretName" -}}
{{- if .Values.externalDatabase.existingSecret -}}
{{- .Values.externalDatabase.existingSecret -}}
{{- else -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "database") }}
{{- end -}}
{{- end -}}

{{- define "durable-workflow.serverDeploymentName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "server") }}
{{- end -}}

{{/*
Validation: required external persistence settings.
The chart deliberately refuses to render if these are missing — bundling a
default in-cluster database would silently break the externals-first contract.
*/}}
{{- define "durable-workflow.validateExternalPersistence" -}}
{{- if not .Values.externalDatabase.host -}}
{{- fail "externalDatabase.host is required. The chart does not bundle a database; point this at your managed MySQL/PostgreSQL endpoint. See k8s/helm/durable-workflow/README.md." -}}
{{- end -}}
{{- end -}}

{{/*
Standard env block consumed by every workload. Wires:
  - the shared ConfigMap (all non-secret config)
  - the app secret (server key, role-scoped tokens) — existing or chart-rendered
  - the database secret (DB_USERNAME, DB_PASSWORD)
*/}}
{{- define "durable-workflow.standardEnvFrom" -}}
- configMapRef:
    name: {{ include "durable-workflow.configMapName" . }}
- secretRef:
    name: {{ include "durable-workflow.appSecretName" . }}
{{- end -}}

{{- define "durable-workflow.databaseCredentialEnv" -}}
- name: DB_USERNAME
  valueFrom:
    secretKeyRef:
      name: {{ include "durable-workflow.databaseSecretName" . }}
      key: {{ .Values.externalDatabase.existingSecretUsernameKey | default "DB_USERNAME" }}
- name: DB_PASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ include "durable-workflow.databaseSecretName" . }}
      key: {{ .Values.externalDatabase.existingSecretPasswordKey | default "DB_PASSWORD" }}
{{- end -}}

{{/*
ConfigMap-backed annotation that triggers a rolling restart when config or
secret content changes (preserves the multi-node "every node uses the same
auth tokens, app version, ... " invariant during upgrades).
*/}}
{{- define "durable-workflow.configChecksumAnnotations" -}}
checksum/config: {{ include (print $.Template.BasePath "/configmap.yaml") . | sha256sum }}
{{- if not .Values.auth.existingSecret }}
checksum/app-secret: {{ include (print $.Template.BasePath "/secret-app.yaml") . | sha256sum }}
{{- end }}
{{- end -}}

{{/*
Argo CD sync-wave annotation for the server Deployment. Empty when
argocd.useSyncWaves is false.
*/}}
{{- define "durable-workflow.argoWorkloadAnnotations" -}}
{{- if .Values.argocd.useSyncWaves }}
argocd.argoproj.io/sync-wave: {{ .Values.argocd.workloadWave | quote }}
{{- end }}
{{- end -}}

{{/*
Native settings the binary would refuse at startup, refused here at render
time instead so a broken rollout never starts. Each rule cites the native
behavior it mirrors.
*/}}
{{- define "durable-workflow.validateNative" -}}
{{- $native := default (dict) .Values.native -}}
{{- if ne (toString .Values.config.auth.driver) "token" -}}
{{- fail (printf "config.auth.driver %q is not supported by the native Server, which accepts only the token driver in a release image." (toString .Values.config.auth.driver)) -}}
{{- end -}}
{{- if .Values.auth.principalTokens -}}
{{- fail "auth.principalTokens is not supported by the native Server, which refuses DW_PRINCIPAL_TOKENS at startup. Use auth.authToken with the role-scoped worker, operator and admin tokens." -}}
{{- end -}}
{{- if and (not .Values.auth.existingSecret) (not .Values.auth.authToken) -}}
{{- fail "auth.authToken is required in native mode: the native Server refuses to start without DW_AUTH_TOKEN. Set auth.authToken, or put DW_AUTH_TOKEN in auth.existingSecret." -}}
{{- end -}}
{{- range $volume := default (list) .Values.server.extraVolumes -}}
{{- if eq $volume.name "server-storage" -}}
{{- fail "The server-storage volume name is reserved for native payload storage. Use native.storage.existingClaim." -}}
{{- end -}}
{{- end -}}
{{- range $mount := default (list) .Values.server.extraVolumeMounts -}}
{{- if or (eq $mount.name "server-storage") (eq (trimSuffix "/" $mount.mountPath) "/app/storage") -}}
{{- fail "The server-storage volume and the /app/storage mount path are reserved for native payload storage. Use native.storage.existingClaim." -}}
{{- end -}}
{{- end -}}
{{- $connection := toString .Values.externalDatabase.connection -}}
{{- $extra := default (dict) .Values.config.extraEnv -}}
{{- if or (eq $connection "sqlite") (eq (toString (get $extra "DB_CONNECTION")) "sqlite") (hasPrefix "sqlite" (toString (get $extra "DB_URL"))) -}}
{{- fail "The chart does not run the native Server on SQLite yet: that needs exactly one replica on a ReadWriteOnce volume at /app/database, which this chart does not provision. Use MySQL, MariaDB or PostgreSQL, or run SQLite with docker-compose.published.yml." -}}
{{- end -}}
{{- if and (not (get (default (dict) (get $native "storage")) "existingClaim")) (or .Values.server.autoscaling.enabled (gt (int (include "durable-workflow.serverReplicas" .)) 1)) -}}
{{- fail "More than one native Server replica (server.replicaCount above 1 or server.autoscaling.enabled) needs native.storage.existingClaim: native keeps external payload objects on pod-local disk, so one pod cannot read an upload another pod accepted. Set a ReadWriteMany claim, or run one replica." -}}
{{- end -}}
{{- $grace := int (default 70 (get $native "terminationGracePeriodSeconds")) -}}
{{- $preStop := int (default 0 (get $native "preStopSleepSeconds")) -}}
{{- $poll := get (default (dict) .Values.config.extraEnv) "DW_WORKER_POLL_TIMEOUT" -}}
{{- if and $poll (le $grace (add $preStop (int $poll))) -}}
{{- fail (printf "native.terminationGracePeriodSeconds (%d) must exceed native.preStopSleepSeconds (%d) plus DW_WORKER_POLL_TIMEOUT (%v): the native Server holds open worker polls for up to that long while it drains on SIGTERM." $grace $preStop $poll) -}}
{{- end -}}
{{- end -}}

{{/*
Authorize the native schema-upgrade hook. schema-upgrade mutates the database
and needs every native Server stopped and a backup taken first
(docs/native-crate.md, Native schema upgrades). The hook therefore renders only in a
real helm upgrade, and only when live cluster state proves the stop: the
release's server Deployment is visible, carries the native runtime marker,
has exactly zero replicas, has no HorizontalPodAutoscaler that could scale it
back up, and no server pod of the release is still running. Anything lookup
cannot prove, such as an install, helm template, a GitOps render or a
client-side dry run, is refused rather than emitting an unchecked Job.
*/}}
{{- define "durable-workflow.validateNativeSchemaUpgradeAuthority" -}}
{{- $manual := "Use the manual schema upgrade in the chart README (Native schema upgrades) instead: scale the Server to zero, back up the database, run schema-upgrade once as your own Job, then start the Server." -}}
{{- if not .Release.IsUpgrade -}}
{{- fail (printf "native.schemaUpgrade.enabled renders the schema-upgrade hook only during helm upgrade of a live native release, where the chart can check that every Server is stopped. This render is an install, helm template or GitOps render. %s" $manual) -}}
{{- end -}}
{{- $namespace := .Release.Namespace -}}
{{- $name := include "durable-workflow.serverDeploymentName" . -}}
{{- $server := lookup "apps/v1" "Deployment" $namespace $name -}}
{{- if not $server -}}
{{- fail (printf "native.schemaUpgrade.enabled needs to see the live Deployment %s to prove every Server is stopped, but it is not visible (for example under a client-side dry run). Run helm upgrade against the cluster, or %s" $name $manual) -}}
{{- end -}}
{{- $marker := default "" (get (default (dict) $server.metadata.annotations) "workflows.durable-workflow.dev/runtime") -}}
{{- if ne $marker "native" -}}
{{- fail (printf "native.schemaUpgrade.enabled upgrades a native schema, but Deployment %s does not carry the native runtime marker, so this release does not run native. A PHP database moves to native through the takeover runbook with chart 5.x, never schema-upgrade." $name) -}}
{{- end -}}
{{- if or (not (hasKey $server.spec "replicas")) (ne (int (get $server.spec "replicas")) 0) -}}
{{- fail (printf "native.schemaUpgrade.enabled needs every native Server stopped and a database backup first, but Deployment %s has %v replicas. Scale it to zero (server.replicaCount=0 with server.autoscaling.enabled=false), wait for its pods to exit, back up the database, then upgrade with native.schemaUpgrade.enabled=true." $name (default "unset" (get $server.spec "replicas"))) -}}
{{- end -}}
{{- if .Values.server.autoscaling.enabled -}}
{{- fail "native.schemaUpgrade.enabled cannot run with server.autoscaling.enabled: the autoscaler could start a Server during the upgrade. Disable autoscaling for the schema upgrade and enable it again afterwards." -}}
{{- end -}}
{{- $autoscalers := lookup "autoscaling/v2" "HorizontalPodAutoscaler" $namespace "" -}}
{{- range $hpa := default (list) $autoscalers.items -}}
{{- $target := default (dict) $hpa.spec.scaleTargetRef -}}
{{- if and (eq (default "" $target.kind) "Deployment") (eq (default "" $target.name) $name) -}}
{{- fail (printf "native.schemaUpgrade.enabled needs every native Server stopped, but HorizontalPodAutoscaler %s targets Deployment %s and could start one. Remove it (server.autoscaling.enabled=false) before the schema upgrade." $hpa.metadata.name $name) -}}
{{- end -}}
{{- end -}}
{{- $pods := lookup "v1" "Pod" $namespace "" -}}
{{- range $pod := default (list) $pods.items -}}
{{- $labels := default (dict) $pod.metadata.labels -}}
{{- $phase := default "Unknown" (get (default (dict) $pod.status) "phase") -}}
{{- if and (eq (default "" (get $labels "app.kubernetes.io/instance")) $.Release.Name) (eq (default "" (get $labels "app.kubernetes.io/component")) "server") (not (has $phase (list "Succeeded" "Failed"))) -}}
{{- fail (printf "native.schemaUpgrade.enabled needs every native Server stopped, but server pod %s is still in phase %s. Wait for it to exit before retrying." $pod.metadata.name $phase) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Database settings for the native schema-upgrade hook. They are inlined so the
hook connects with this upgrade's values rather than the previous release's
ConfigMap.
*/}}
{{- define "durable-workflow.nativeSchemaUpgradeEnv" -}}
{{- $upgrade := .Values.native.schemaUpgrade -}}
- name: DB_CONNECTION
  value: {{ .Values.externalDatabase.connection | quote }}
- name: DB_HOST
  value: {{ .Values.externalDatabase.host | quote }}
- name: DB_PORT
  value: {{ .Values.externalDatabase.port | quote }}
- name: DB_DATABASE
  value: {{ .Values.externalDatabase.database | quote }}
{{- with .Values.externalDatabase.socket }}
- name: DB_SOCKET
  value: {{ . | quote }}
{{- end }}
{{- with .Values.externalDatabase.sslMode }}
- name: DB_SSLMODE
  value: {{ . | quote }}
{{- end }}
{{- if .Values.externalDatabase.tls.existingSecret }}
- name: DB_SSLROOTCERT
  value: {{ include "durable-workflow.databaseTlsCaPath" . | quote }}
{{- end }}
{{- range $k, $v := .Values.config.extraEnv }}
- name: {{ $k }}
  value: {{ $v | quote }}
{{- end }}
{{- if $upgrade.existingSecret }}
- name: DB_USERNAME
  valueFrom:
    secretKeyRef:
      name: {{ $upgrade.existingSecret | quote }}
      key: {{ $upgrade.existingSecretUsernameKey | default "DB_USERNAME" | quote }}
- name: DB_PASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ $upgrade.existingSecret | quote }}
      key: {{ $upgrade.existingSecretPasswordKey | default "DB_PASSWORD" | quote }}
{{- else if .Values.externalDatabase.existingSecret }}
{{ include "durable-workflow.databaseCredentialEnv" . }}
{{- else }}
- name: DB_USERNAME
  value: {{ required "externalDatabase.auth.username is required when externalDatabase.existingSecret is empty" .Values.externalDatabase.auth.username | quote }}
- name: DB_PASSWORD
  value: {{ required "externalDatabase.auth.password is required when externalDatabase.existingSecret is empty" .Values.externalDatabase.auth.password | quote }}
{{- end }}
{{- end -}}

{{- define "durable-workflow.nativeSchemaUpgradeJobName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "schema-upgrade") }}
{{- end -}}

{{/*
Container resources for native pods: the configured requests and limits, plus
an ephemeral-storage request and limit from native.ephemeralStorage unless the
resources already name one. The payload emptyDir counts toward the pod's
ephemeral storage, so the limit also bounds it.
*/}}
{{- define "durable-workflow.nativeResources" -}}
{{- $resources := deepCopy (default (dict) .resources) -}}
{{- $ephemeral := default (dict) .ephemeralStorage -}}
{{- range $kind, $key := dict "requests" "request" "limits" "limit" -}}
{{- $value := get $ephemeral $key -}}
{{- if $value -}}
{{- $section := default (dict) (get $resources $kind) -}}
{{- if not (hasKey $section "ephemeral-storage") -}}
{{- $_ := set $section "ephemeral-storage" $value -}}
{{- end -}}
{{- $_ := set $resources $kind $section -}}
{{- end -}}
{{- end -}}
{{- toYaml $resources -}}
{{- end -}}

{{/*
The server replica count. Empty takes the default of one native pod, because
more than one needs a shared payload claim. An explicit value, including 0,
is used as given.
*/}}
{{- define "durable-workflow.serverReplicas" -}}
{{- $replicas := .Values.server.replicaCount -}}
{{- if or (kindIs "invalid" $replicas) (eq (toString $replicas) "") -}}
1
{{- else -}}
{{- int $replicas -}}
{{- end -}}
{{- end -}}

{{/*
Metadata keys only the chart may set: its authority markers, which the runtime
check and the schema-upgrade gate trust, and
Helm's hook keys, which decide when a database-mutating Job runs.
*/}}
{{- define "durable-workflow.reservedMetadataKey" -}}
{{- if or (hasPrefix "workflows.durable-workflow.dev/" .) (has . (list "helm.sh/hook" "helm.sh/hook-weight" "helm.sh/hook-delete-policy")) -}}true{{- end -}}
{{- end -}}

{{/*
Refuse any user-supplied label or annotation map that sets a reserved key.
*/}}
{{- define "durable-workflow.validateReservedMetadata" -}}
{{- $maps := dict
  "commonAnnotations" .Values.commonAnnotations
  "commonLabels" .Values.commonLabels
  "server.podAnnotations" .Values.server.podAnnotations
  "server.podLabels" .Values.server.podLabels
  "server.service.annotations" .Values.server.service.annotations
  "server.ingress.annotations" .Values.server.ingress.annotations
  "serviceAccount.annotations" .Values.serviceAccount.annotations -}}
{{- range $path, $map := $maps -}}
{{- range $key, $_ := default (dict) $map -}}
{{- if include "durable-workflow.reservedMetadataKey" $key -}}
{{- fail (printf "%s sets the reserved key %q. Keys under workflows.durable-workflow.dev/ and the helm.sh/hook keys are set only by the chart, which relies on them for the runtime and schema-upgrade checks. Remove it." $path $key) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
User labels or annotations for one object: the given maps merged in order,
without reserved keys and without any key the chart itself sets on that object
("chart" holds the chart's own YAML for it). The caller emits the chart's keys
after this output, so the rendered map has no duplicate key and a user value
can never shadow a chart value, even if validateReservedMetadata were skipped.
*/}}
{{- define "durable-workflow.userMetadata" -}}
{{- $merged := dict -}}
{{- range $map := .maps -}}
{{- $merged = mergeOverwrite $merged (deepCopy (default (dict) $map)) -}}
{{- end -}}
{{- $chart := dict -}}
{{- range $yaml := default (list) .chart -}}
{{- $chart = mergeOverwrite $chart (default (dict) (fromYaml $yaml)) -}}
{{- end -}}
{{- range $key := keys $merged -}}
{{- if or (hasKey $chart $key) (include "durable-workflow.reservedMetadataKey" $key) -}}
{{- $_ := unset $merged $key -}}
{{- end -}}
{{- end -}}
{{- if $merged -}}
{{- toYaml $merged -}}
{{- end -}}
{{- end -}}
