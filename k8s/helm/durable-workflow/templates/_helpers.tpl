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
The Server runtime this release runs: "native" (the single-process 3.x
Server) or "php" (the frozen 2.x Server with its worker, scheduler and
migration Job). An explicit runtime value wins. Left empty, a new install runs
native, and an upgrade stays native only when the live server Deployment
carries the native runtime marker. Any other upgrade, such as a release that
chart 0.x installed with PHP, must choose, so helm upgrade never moves a PHP
installation to native on its own (server#946).
*/}}
{{- define "durable-workflow.runtime" -}}
{{- $runtime := toString (default "" .Values.runtime) -}}
{{- if $runtime -}}
{{- if not (has $runtime (list "native" "php")) -}}
{{- fail (printf "runtime %q is not supported. Use native or php." $runtime) -}}
{{- end -}}
{{- $runtime -}}
{{- else if .Release.IsUpgrade -}}
{{- $server := lookup "apps/v1" "Deployment" .Release.Namespace (include "durable-workflow.serverDeploymentName" .) -}}
{{- $marker := "" -}}
{{- if $server -}}
{{- $marker = default "" (get (default (dict) $server.metadata.annotations) "workflows.durable-workflow.dev/runtime") -}}
{{- end -}}
{{- if eq $marker "native" -}}
native
{{- else if $server -}}
{{- fail (printf "Release %s runs the PHP 2.x Server: its Deployment %s has no native runtime marker. This chart now defaults to the native 3.x Server but never switches an existing PHP release on its own. To stay on PHP, set runtime=php and pin image.tag to your 2.x release (the final one is 2.11.8). To move to native, take over the PHP database with the native image first, then set runtime=native. See docs/UPGRADING.md in the chart (durable-workflow/server#946)." .Release.Name $server.metadata.name) -}}
{{- else -}}
{{- fail (printf "Cannot confirm the runtime of release %s because its server Deployment is not visible (for example under a client-side dry run). Set runtime=native or runtime=php explicitly. See docs/UPGRADING.md in the chart (durable-workflow/server#946)." .Release.Name) -}}
{{- end -}}
{{- else -}}
native
{{- end -}}
{{- end -}}

{{- define "durable-workflow.isNative" -}}
{{- if eq (include "durable-workflow.runtime" .) "native" -}}true{{- end -}}
{{- end -}}

{{- define "durable-workflow.isPhp" -}}
{{- if eq (include "durable-workflow.runtime" .) "php" -}}true{{- end -}}
{{- end -}}

{{/*
The Server line an image tag names: "native" for 3.x and later and for the
rolling latest tag, "php" for 2.x and earlier, empty for a custom tag.
*/}}
{{- define "durable-workflow.imageTagRuntime" -}}
{{- $tag := toString . -}}
{{- if or (eq $tag "latest") (regexMatch "^v?([3-9]|[1-9][0-9]+)(\\.|$)" $tag) -}}
native
{{- else if regexMatch "^v?[0-2](\\.|$)" $tag -}}
php
{{- end -}}
{{- end -}}

{{/*
Image reference. Prefers digest over tag; tag falls back to .Chart.AppVersion.
A tag must belong to the selected runtime: the native image has no artisan,
queue worker or scheduler, and the PHP image cannot serve a native schema.
*/}}
{{- define "durable-workflow.image" -}}
{{- $registry := .Values.image.registry | default "docker.io" -}}
{{- $repo := .Values.image.repository -}}
{{- if .Values.image.digest -}}
{{- printf "%s/%s@%s" $registry $repo .Values.image.digest -}}
{{- else -}}
{{- $tag := toString (.Values.image.tag | default .Chart.AppVersion) -}}
{{- $runtime := include "durable-workflow.runtime" . -}}
{{- $tagRuntime := include "durable-workflow.imageTagRuntime" $tag -}}
{{- if and (eq $runtime "php") (eq $tagRuntime "native") -}}
{{- fail (printf "image.tag %s selects the native 3.x Server, but runtime is php, which runs PHP 2.x images only. Set runtime=native to run native, or pin a 2.x tag such as 2.11.8 to stay on PHP. See docs/UPGRADING.md in the chart (durable-workflow/server#946)." $tag) -}}
{{- else if and (eq $runtime "native") (eq $tagRuntime "php") -}}
{{- fail (printf "image.tag %s selects the PHP 2.x Server, but runtime is native. Set runtime=php to keep running PHP 2.x, or use a native 3.x tag. See docs/UPGRADING.md in the chart (durable-workflow/server#946)." $tag) -}}
{{- end -}}
{{- printf "%s/%s:%s" $registry $repo $tag -}}
{{- end -}}
{{- end -}}

{{/*
APP_VERSION for PHP roles: an explicit config.appVersion, else a 2.x image
tag. Otherwise it is omitted and the PHP image reports its own source
release, because the chart's appVersion names the native Server.
*/}}
{{- define "durable-workflow.phpAppVersion" -}}
{{- if .Values.config.appVersion -}}
{{- .Values.config.appVersion -}}
{{- else if and (not .Values.image.digest) (eq (include "durable-workflow.imageTagRuntime" (toString .Values.image.tag)) "php") -}}
{{- .Values.image.tag -}}
{{- end -}}
{{- end -}}

{{/*
Classify memo storage from an immutable official Server tag. Opaque images are
resolved by an explicit capability declaration or an existing workload marker.
*/}}
{{- define "durable-workflow.memoPayloadStorageForImage" -}}
{{- $image := toString . -}}
{{- $normalized := regexReplaceAll "^index\\.docker\\.io/" $image "docker.io/" -}}
{{- if eq $normalized "docker.io/durableworkflow/server:2.11.8" -}}
dual-v1
{{- else if regexMatch "^docker\\.io/durableworkflow/server:2\\.0\\.0-rc\\.[0-9]+$" $normalized -}}
{{- $releaseCandidate := atoi (regexFind "[0-9]+$" $normalized) -}}
{{- if le $releaseCandidate 46 -}}
raw-json-v1
{{- else if le $releaseCandidate 48 -}}
envelope-v1
{{- else -}}
dual-v1
{{- end -}}
{{- else -}}
unknown
{{- end -}}
{{- end -}}

{{/*
Resolve the target image's memo-storage identity. A declaration is required
for custom repositories, custom tags, and digest pins because Helm cannot
inspect OCI image metadata. It may not contradict a recognized official tag.
*/}}
{{- define "durable-workflow.targetMemoPayloadStorage" -}}
{{- $image := include "durable-workflow.image" . -}}
{{- $detected := include "durable-workflow.memoPayloadStorageForImage" $image | trim -}}
{{- $declared := default "" .Values.image.memoPayloadStorage -}}
{{- if and $declared (not (has $declared (list "raw-json-v1" "envelope-v1" "dual-v1"))) -}}
{{- fail (printf "memo payload transition cannot use image.memoPayloadStorage %q; expected raw-json-v1, envelope-v1, or dual-v1" $declared) -}}
{{- end -}}
{{- if ne $detected "unknown" -}}
{{- if and $declared (ne $declared $detected) -}}
{{- fail (printf "memo payload transition cannot use image.memoPayloadStorage %s because recognized Server image %s has %s capability" $declared $image $detected) -}}
{{- end -}}
{{- $detected -}}
{{- else if $declared -}}
{{- $declared -}}
{{- else -}}
unknown
{{- end -}}
{{- end -}}

{{/*
Read a named container image from a pod template or live pod spec.
*/}}
{{- define "durable-workflow.memoPayloadContainerImage" -}}
{{- $containerName := .container -}}
{{- range $container := default (list) .containers -}}
{{- if eq $container.name $containerName -}}
{{- default "" $container.image -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Classify one workload image. Live child objects carry their own marker in
current chart releases. The exact parent template image and marker are a safe
fallback for objects created by older chart releases that predate that marker.
*/}}
{{- define "durable-workflow.memoPayloadStorageForWorkloadImage" -}}
{{- $image := default "" .image -}}
{{- $detected := include "durable-workflow.memoPayloadStorageForImage" $image | trim -}}
{{- $annotations := default (dict) .annotations -}}
{{- $marked := default "" (get $annotations "workflows.durable-workflow.dev/memo-payload-storage") -}}
{{- if and (eq $detected "unknown") (has $marked (list "raw-json-v1" "dual-v1")) -}}
{{- $marked -}}
{{- else if and (eq $detected "unknown") (eq $image (default "" .fallbackImage)) -}}
{{- $fallbackAnnotations := default (dict) .fallbackAnnotations -}}
{{- $fallbackMarked := default "" (get $fallbackAnnotations "workflows.durable-workflow.dev/memo-payload-storage") -}}
{{- if has $fallbackMarked (list "raw-json-v1" "dual-v1") -}}
{{- $fallbackMarked -}}
{{- else -}}
{{- $detected -}}
{{- end -}}
{{- else -}}
{{- $detected -}}
{{- end -}}
{{- end -}}

{{/*
Fail closed before an envelope-only or unidentified Server revision can remain
active while the dual memo representation is installed. The decision uses the
live execution image and storage-capability marker, never desired state or the
chart version label as proof that an old execution has stopped.
*/}}
{{- define "durable-workflow.validateMemoPayloadTransition" -}}
{{- if and .Release.IsUpgrade (include "durable-workflow.isPhp" .) -}}
{{- $targetImage := include "durable-workflow.image" . -}}
{{- $targetStorage := include "durable-workflow.targetMemoPayloadStorage" . | trim -}}
{{- if or (eq $targetStorage "unknown") (eq $targetStorage "envelope-v1") -}}
{{- fail (printf "memo payload transition cannot target Server image %s with %s storage capability. Use a raw-json-v1 or dual-v1 image; custom tags and digest pins must set image.memoPayloadStorage to the image's verified capability." $targetImage $targetStorage) -}}
{{- end -}}
{{- $namespace := .Release.Namespace -}}
{{- $server := lookup "apps/v1" "Deployment" $namespace (include "durable-workflow.serverDeploymentName" .) -}}
{{- $worker := lookup "apps/v1" "Deployment" $namespace (include "durable-workflow.workerDeploymentName" .) -}}
{{- $scheduler := lookup "batch/v1" "CronJob" $namespace (include "durable-workflow.schedulerCronJobName" .) -}}
{{- $pods := lookup "v1" "Pod" $namespace "" -}}
{{- $jobs := lookup "batch/v1" "Job" $namespace "" -}}
{{- range $entry := list (dict "workload" $server "container" "server") (dict "workload" $worker "container" "worker") -}}
{{- $workload := get $entry "workload" -}}
{{- if $workload -}}
{{- $replicas := 1 -}}
{{- if hasKey $workload.spec "replicas" -}}
{{- $replicas = int (get $workload.spec "replicas") -}}
{{- end -}}
{{- if gt $replicas 0 -}}
{{- $image := include "durable-workflow.memoPayloadContainerImage" (dict "containers" $workload.spec.template.spec.containers "container" (get $entry "container")) | trim -}}
{{- $annotations := default (dict) $workload.metadata.annotations -}}
{{- $storage := include "durable-workflow.memoPayloadStorageForWorkloadImage" (dict "image" $image "annotations" $annotations) | trim -}}
{{- if not (has $storage (list "raw-json-v1" "dual-v1")) -}}
{{- fail (printf "memo payload transition cannot run while workload %s has %d replicas using Server image %s with %s storage capability. Scale the Server and worker Deployments to zero and suspend the scheduler CronJob before retrying; Server 2.0.0-rc.47 and rc.48 cannot coexist with the dual representation." $workload.metadata.name $replicas (default "unknown" $image) $storage) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- $selectorInstance := .Release.Name -}}
{{- range $pod := default (list) $pods.items -}}
{{- $labels := default (dict) $pod.metadata.labels -}}
{{- $component := default "" (get $labels "app.kubernetes.io/component") -}}
{{- $managed := and (eq (default "" (get $labels "app.kubernetes.io/instance")) $selectorInstance) (has $component (list "server" "worker")) -}}
{{- $status := default (dict) $pod.status -}}
{{- $phase := default "Unknown" (get $status "phase") -}}
{{- if and $managed (not (has $phase (list "Succeeded" "Failed"))) -}}
{{- $workload := dict -}}
{{- if eq $component "server" -}}
{{- $workload = $server -}}
{{- else if eq $component "worker" -}}
{{- $workload = $worker -}}
{{- end -}}
{{- $fallbackImage := "" -}}
{{- $fallbackAnnotations := dict -}}
{{- if $workload -}}
{{- $fallbackImage = include "durable-workflow.memoPayloadContainerImage" (dict "containers" $workload.spec.template.spec.containers "container" $component) | trim -}}
{{- $fallbackAnnotations = default (dict) $workload.metadata.annotations -}}
{{- end -}}
{{- $image := include "durable-workflow.memoPayloadContainerImage" (dict "containers" $pod.spec.containers "container" $component) | trim -}}
{{- $annotations := default (dict) $pod.metadata.annotations -}}
{{- $storage := include "durable-workflow.memoPayloadStorageForWorkloadImage" (dict "image" $image "annotations" $annotations "fallbackImage" $fallbackImage "fallbackAnnotations" $fallbackAnnotations) | trim -}}
{{- if not (has $storage (list "raw-json-v1" "dual-v1")) -}}
{{- $executionState := printf "active in phase %s" $phase -}}
{{- if $pod.metadata.deletionTimestamp -}}
{{- $executionState = printf "terminating in phase %s" $phase -}}
{{- end -}}
{{- fail (printf "memo payload transition cannot run while managed %s pod %s is %s using Server image %s with %s storage capability. Wait for incompatible or unidentified Server and worker pods to reach a terminal phase or be deleted before retrying." $component $pod.metadata.name $executionState (default "unknown" $image) $storage) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if and $scheduler (not $scheduler.spec.suspend) -}}
{{- $image := include "durable-workflow.memoPayloadContainerImage" (dict "containers" $scheduler.spec.jobTemplate.spec.template.spec.containers "container" "scheduler") | trim -}}
{{- $annotations := default (dict) $scheduler.metadata.annotations -}}
{{- $storage := include "durable-workflow.memoPayloadStorageForWorkloadImage" (dict "image" $image "annotations" $annotations) | trim -}}
{{- if not (has $storage (list "raw-json-v1" "dual-v1")) -}}
{{- fail (printf "memo payload transition cannot run while scheduler CronJob %s is active using Server image %s with %s storage capability. Suspend it and scale the Server and worker Deployments to zero before retrying." $scheduler.metadata.name (default "unknown" $image) $storage) -}}
{{- end -}}
{{- end -}}
{{- $schedulerName := include "durable-workflow.schedulerCronJobName" . -}}
{{- $schedulerImage := "" -}}
{{- $schedulerAnnotations := dict -}}
{{- if $scheduler -}}
{{- $schedulerImage = include "durable-workflow.memoPayloadContainerImage" (dict "containers" $scheduler.spec.jobTemplate.spec.template.spec.containers "container" "scheduler") | trim -}}
{{- $schedulerAnnotations = default (dict) $scheduler.metadata.annotations -}}
{{- end -}}
{{- range $job := default (list) $jobs.items -}}
{{- $ownedByScheduler := false -}}
{{- range $owner := default (list) $job.metadata.ownerReferences -}}
{{- if and (eq (default "" $owner.kind) "CronJob") (eq (default "" $owner.name) $schedulerName) -}}
{{- $ownedByScheduler = true -}}
{{- end -}}
{{- end -}}
{{- $labels := default (dict) $job.metadata.labels -}}
{{- $templateLabels := default (dict) $job.spec.template.metadata.labels -}}
{{- $labeledAsScheduler := or (and (eq (default "" (get $labels "app.kubernetes.io/instance")) $selectorInstance) (eq (default "" (get $labels "app.kubernetes.io/component")) "scheduler")) (and (eq (default "" (get $templateLabels "app.kubernetes.io/instance")) $selectorInstance) (eq (default "" (get $templateLabels "app.kubernetes.io/component")) "scheduler")) -}}
{{- $terminal := false -}}
{{- $jobStatus := default (dict) $job.status -}}
{{- range $condition := default (list) (get $jobStatus "conditions") -}}
{{- if and (has (default "" $condition.type) (list "Complete" "Failed")) (eq (default "" $condition.status) "True") -}}
{{- $terminal = true -}}
{{- end -}}
{{- end -}}
{{- if and (or $ownedByScheduler $labeledAsScheduler) (not $terminal) -}}
{{- $image := include "durable-workflow.memoPayloadContainerImage" (dict "containers" $job.spec.template.spec.containers "container" "scheduler") | trim -}}
{{- $annotations := default (dict) $job.metadata.annotations -}}
{{- $storage := include "durable-workflow.memoPayloadStorageForWorkloadImage" (dict "image" $image "annotations" $annotations "fallbackImage" $schedulerImage "fallbackAnnotations" $schedulerAnnotations) | trim -}}
{{- if not (has $storage (list "raw-json-v1" "dual-v1")) -}}
{{- fail (printf "memo payload transition cannot run while scheduler Job %s is active or terminating using Server image %s with %s storage capability. Wait for incompatible or unidentified scheduler Jobs to complete, fail, or be deleted before retrying." $job.metadata.name (default "unknown" $image) $storage) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- range $pod := default (list) $pods.items -}}
{{- $labels := default (dict) $pod.metadata.labels -}}
{{- $managed := and (eq (default "" (get $labels "app.kubernetes.io/instance")) $selectorInstance) (eq (default "" (get $labels "app.kubernetes.io/component")) "scheduler") -}}
{{- $status := default (dict) $pod.status -}}
{{- $phase := default "Unknown" (get $status "phase") -}}
{{- if and $managed (not (has $phase (list "Succeeded" "Failed"))) -}}
{{- $image := include "durable-workflow.memoPayloadContainerImage" (dict "containers" $pod.spec.containers "container" "scheduler") | trim -}}
{{- $annotations := default (dict) $pod.metadata.annotations -}}
{{- $storage := include "durable-workflow.memoPayloadStorageForWorkloadImage" (dict "image" $image "annotations" $annotations "fallbackImage" $schedulerImage "fallbackAnnotations" $schedulerAnnotations) | trim -}}
{{- if not (has $storage (list "raw-json-v1" "dual-v1")) -}}
{{- $executionState := printf "active in phase %s" $phase -}}
{{- if $pod.metadata.deletionTimestamp -}}
{{- $executionState = printf "terminating in phase %s" $phase -}}
{{- end -}}
{{- fail (printf "memo payload transition cannot run while scheduler pod %s is %s using Server image %s with %s storage capability. Wait for incompatible or unidentified scheduler pods to reach a terminal phase or be deleted before retrying." $pod.metadata.name $executionState (default "unknown" $image) $storage) -}}
{{- end -}}
{{- end -}}
{{- end -}}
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
Whether the bootstrap Job runs before regular chart resources exist.
*/}}
{{- define "durable-workflow.bootstrapRunsBeforeResources" -}}
{{- if and .Values.bootstrap.enabled (or .Values.bootstrap.useHelmHooks .Values.argocd.useSyncWaves) -}}true{{- end -}}
{{- end -}}

{{/*
Bootstrap Job service account. When the chart creates the workload service
account but the bootstrap Job runs earlier via hooks or sync waves, use the
namespace default service account for the bootstrap Job instead.
*/}}
{{- define "durable-workflow.bootstrapServiceAccountName" -}}
{{- if and .Values.serviceAccount.create (eq (include "durable-workflow.bootstrapRunsBeforeResources" .) "true") -}}
default
{{- else -}}
{{- include "durable-workflow.serviceAccountName" . -}}
{{- end }}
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

{{- define "durable-workflow.redisSecretName" -}}
{{- if .Values.externalRedis.existingSecret -}}
{{- .Values.externalRedis.existingSecret -}}
{{- else -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "redis") }}
{{- end -}}
{{- end -}}

{{- define "durable-workflow.bootstrapJobName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "migrate") }}
{{- end -}}

{{- define "durable-workflow.serverDeploymentName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "server") }}
{{- end -}}

{{- define "durable-workflow.workerDeploymentName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "worker") }}
{{- end -}}

{{- define "durable-workflow.schedulerCronJobName" -}}
{{ include "durable-workflow.componentName" (dict "context" . "component" "scheduler") }}
{{- end -}}

{{/*
Validation: required external persistence settings.
The chart deliberately refuses to render if these are missing — bundling a
default in-cluster database would silently break the externals-first contract.
*/}}
{{- define "durable-workflow.validateExternalPersistence" -}}
{{- if and (include "durable-workflow.isPhp" .) (eq (toString .Values.externalDatabase.connection) "sqlite") -}}
{{- fail "PHP mode does not run on SQLite. Use MySQL, MariaDB or PostgreSQL." -}}
{{- end -}}
{{- if not .Values.externalDatabase.host -}}
{{- fail "externalDatabase.host is required. The chart does not bundle a database; point this at your managed MySQL/PostgreSQL endpoint. See k8s/helm/durable-workflow/README.md." -}}
{{- end -}}
{{- if and (include "durable-workflow.isPhp" .) (not .Values.externalRedis.host) -}}
{{- fail "externalRedis.host is required for the multi-node correctness contract. Point this at your managed Redis (ElastiCache, Memorystore, Sentinel, etc.). See k8s/helm/durable-workflow/README.md." -}}
{{- end -}}
{{- end -}}

{{/*
Standard env block consumed by every workload. Wires:
  - the shared ConfigMap (all non-secret config)
  - the app secret (server key, role-scoped tokens) — existing or chart-rendered
  - the database secret (DB_USERNAME, DB_PASSWORD)
  - the Redis secret (optional — keys flagged optional so anonymous Redis works)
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

{{- define "durable-workflow.standardEnv" -}}
{{ include "durable-workflow.databaseCredentialEnv" . }}
- name: REDIS_USERNAME
  valueFrom:
    secretKeyRef:
      name: {{ include "durable-workflow.redisSecretName" . }}
      key: {{ .Values.externalRedis.existingSecretUsernameKey | default "REDIS_USERNAME" }}
      optional: true
- name: REDIS_PASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ include "durable-workflow.redisSecretName" . }}
      key: {{ .Values.externalRedis.existingSecretPasswordKey | default "REDIS_PASSWORD" }}
      optional: true
{{- end -}}

{{/*
Bootstrap hook envFrom block. Existing Secrets are assumed to be managed out of band.
*/}}
{{- define "durable-workflow.bootstrapEnvFrom" -}}
{{- if eq (include "durable-workflow.bootstrapRunsBeforeResources" .) "true" }}
{{- if .Values.auth.existingSecret }}
- secretRef:
    name: {{ include "durable-workflow.appSecretName" . }}
{{- end }}
{{- else }}
{{- include "durable-workflow.standardEnvFrom" . }}
{{- end }}
{{- end -}}

{{/*
Bootstrap hook env block. Inline chart-managed config/secrets so the Job does
not depend on regular resources Helm or Argo create afterward.
*/}}
{{- define "durable-workflow.bootstrapEnv" -}}
{{- if eq (include "durable-workflow.bootstrapRunsBeforeResources" .) "true" }}
- name: APP_NAME
  value: {{ .Values.config.appName | quote }}
{{- with include "durable-workflow.phpAppVersion" . }}
- name: APP_VERSION
  value: {{ . | quote }}
{{- end }}
- name: APP_ENV
  value: {{ .Values.config.appEnv | quote }}
- name: APP_DEBUG
  value: {{ .Values.config.appDebug | quote }}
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
- name: REDIS_HOST
  value: {{ .Values.externalRedis.host | quote }}
- name: REDIS_PORT
  value: {{ .Values.externalRedis.port | quote }}
- name: REDIS_DB
  value: {{ .Values.externalRedis.database | quote }}
{{- if .Values.externalRedis.tls }}
- name: REDIS_SCHEME
  value: "tls"
{{- end }}
- name: QUEUE_CONNECTION
  value: "redis"
- name: CACHE_STORE
  value: "redis"
- name: DW_AUTH_DRIVER
  value: {{ .Values.config.auth.driver | quote }}
- name: DW_AUTH_BACKWARD_COMPATIBLE
  value: {{ .Values.config.auth.backwardCompatible | quote }}
- name: DW_METRICS_WORKFLOW_TASK_FAILURE_TYPE_LIMIT
  value: {{ .Values.config.metrics.workflowTaskFailureTypeLimit | quote }}
{{- range $k, $v := .Values.config.extraEnv }}
- name: {{ $k }}
  value: {{ $v | quote }}
{{- end }}
{{- if not .Values.auth.existingSecret }}
{{- if .Values.auth.serverKey }}
- name: DW_SERVER_KEY
  value: {{ .Values.auth.serverKey | quote }}
{{- end }}
{{- if .Values.auth.authToken }}
- name: DW_AUTH_TOKEN
  value: {{ .Values.auth.authToken | quote }}
{{- end }}
{{- if .Values.auth.principalTokens }}
- name: DW_PRINCIPAL_TOKENS
  value: {{ .Values.auth.principalTokens | quote }}
{{- end }}
{{- if .Values.auth.workerToken }}
- name: DW_WORKER_TOKEN
  value: {{ .Values.auth.workerToken | quote }}
{{- end }}
{{- if .Values.auth.operatorToken }}
- name: DW_OPERATOR_TOKEN
  value: {{ .Values.auth.operatorToken | quote }}
{{- end }}
{{- if .Values.auth.adminToken }}
- name: DW_ADMIN_TOKEN
  value: {{ .Values.auth.adminToken | quote }}
{{- end }}
{{- range $k, $v := .Values.auth.extra }}
- name: {{ $k }}
  value: {{ $v | quote }}
{{- end }}
{{- end }}
{{- if .Values.externalDatabase.existingSecret }}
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
{{- else }}
- name: DB_USERNAME
  value: {{ required "externalDatabase.auth.username is required when externalDatabase.existingSecret is empty" .Values.externalDatabase.auth.username | quote }}
- name: DB_PASSWORD
  value: {{ required "externalDatabase.auth.password is required when externalDatabase.existingSecret is empty" .Values.externalDatabase.auth.password | quote }}
{{- end }}
{{- if .Values.externalRedis.existingSecret }}
- name: REDIS_USERNAME
  valueFrom:
    secretKeyRef:
      name: {{ include "durable-workflow.redisSecretName" . }}
      key: {{ .Values.externalRedis.existingSecretUsernameKey | default "REDIS_USERNAME" }}
      optional: true
- name: REDIS_PASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ include "durable-workflow.redisSecretName" . }}
      key: {{ .Values.externalRedis.existingSecretPasswordKey | default "REDIS_PASSWORD" }}
      optional: true
{{- else }}
{{- with .Values.externalRedis.auth.username }}
- name: REDIS_USERNAME
  value: {{ . | quote }}
{{- end }}
{{- with .Values.externalRedis.auth.password }}
- name: REDIS_PASSWORD
  value: {{ . | quote }}
{{- end }}
{{- end }}
{{- else }}
{{- include "durable-workflow.standardEnv" . }}
{{- end }}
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
Argo CD sync-wave annotations. Empty when argocd.useSyncWaves is false.
Bootstrap Jobs render with the lower wave so workloads wait on them.
*/}}
{{- define "durable-workflow.argoBootstrapAnnotations" -}}
{{- if .Values.argocd.useSyncWaves }}
argocd.argoproj.io/sync-wave: {{ .Values.argocd.bootstrapWave | quote }}
argocd.argoproj.io/hook: Sync
argocd.argoproj.io/hook-delete-policy: BeforeHookCreation
{{- end }}
{{- end -}}

{{- define "durable-workflow.argoWorkloadAnnotations" -}}
{{- if .Values.argocd.useSyncWaves }}
argocd.argoproj.io/sync-wave: {{ .Values.argocd.workloadWave | quote }}
{{- end }}
{{- end -}}

{{- define "durable-workflow.fluxDependsOnAnnotation" -}}
{{- if .Values.flux.useDependsOn }}
kustomize.toolkit.fluxcd.io/depends-on: {{ printf "%s/%s" .Release.Namespace (include "durable-workflow.bootstrapJobName" .) | quote }}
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
{{- fail (printf "native.schemaUpgrade.enabled upgrades a native schema, but Deployment %s does not carry the native runtime marker, so this release does not run native. A PHP database moves to native through the takeover runbook, never schema-upgrade." $name) -}}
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
Database settings for the native schema-upgrade hook. They are inlined, as
the PHP bootstrap hook's are, so the hook connects with this upgrade's values
rather than the previous release's ConfigMap.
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
The server replica count. Empty takes the runtime's default: one native pod,
because more than one needs a shared payload claim, or two PHP pods as in
chart 0.x. An explicit value, including 0, is used as given.
*/}}
{{- define "durable-workflow.serverReplicas" -}}
{{- $replicas := .Values.server.replicaCount -}}
{{- if or (kindIs "invalid" $replicas) (eq (toString $replicas) "") -}}
{{- if include "durable-workflow.isNative" . -}}1{{- else -}}2{{- end -}}
{{- else -}}
{{- int $replicas -}}
{{- end -}}
{{- end -}}

{{/*
Metadata keys only the chart may set: its authority markers, which the runtime
selection, the memo transition guard and the schema-upgrade gate trust, and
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
  "worker.podAnnotations" .Values.worker.podAnnotations
  "worker.podLabels" .Values.worker.podLabels
  "scheduler.podAnnotations" .Values.scheduler.podAnnotations
  "scheduler.podLabels" .Values.scheduler.podLabels
  "bootstrap.podAnnotations" .Values.bootstrap.podAnnotations
  "bootstrap.podLabels" .Values.bootstrap.podLabels
  "serviceAccount.annotations" .Values.serviceAccount.annotations -}}
{{- range $path, $map := $maps -}}
{{- range $key, $_ := default (dict) $map -}}
{{- if include "durable-workflow.reservedMetadataKey" $key -}}
{{- fail (printf "%s sets the reserved key %q. Keys under workflows.durable-workflow.dev/ and the helm.sh/hook keys are set only by the chart, which relies on them for the runtime, memo storage and schema-upgrade checks. Remove it." $path $key) -}}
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
