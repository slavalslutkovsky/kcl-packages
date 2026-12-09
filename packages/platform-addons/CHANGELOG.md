## 0.1.3 (2026-12-09)

### 🩹 Fixes

- **platform-addons:** pull istio charts from gcr.io OCI registry ([7bbba91](https://github.com/slavalslutkovsky/kcl-packages/commit/7bbba91))

### ❤️ Thank You

- yurikrupnik @yurikrupnik

## 0.1.2 (2026-12-07)

This was a version bump only for platform-addons to align it with other projects, there were no code changes.

## 0.1.1 (2026-11-25)

### 🚀 Features

- **platform-addons:** add package mapping client detection to addons ([d14670b](https://github.com/slavalslutkovsky/kcl-packages/commit/d14670b))

### ❤️ Thank You

- yurikrupnik @yurikrupnik

## 0.1.0 (2026-11-25)

### 🚀 Features

- **platform-addons:** new package. Maps a client's detected API groups and kinds to platform addons (Helm charts, kustomize paths, plain manifests, per-cloud Crossplane provider families, the `platform.shluviza.com` XR APIs) and emits them as Flux or Argo CD install objects, with `addons`, `unmapped` and `warnings` for the ClientPlatform controller. Catalog versions and values follow gitops' `platform/` releases.
