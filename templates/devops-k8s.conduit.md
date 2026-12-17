---
project: devops-k8s-infra
skills:
  - kubernetes-ops
  - kubernetes-hardening
  - terraform-skill
  - github-actions
mcps:
  - kubernetes
  - docker
  - github
boost_tags:
  - kubernetes
  - k8s
  - terraform
  - devops
extra_skills_paths: []
strict: false
---

# DevOps & Kubernetes Infrastructure Project Link

This repository manages Kubernetes manifests, Helm/Kustomize overlays, and cloud infrastructure-as-code.

## Engineering Conventions

- Never commit plaintext credentials, kubeconfigs, or cloud tokens; use external secrets or `${VAR}` placeholders.
- Enforce non-root security contexts, resource requests/limits, readiness/liveness probes (`/healthz`, `/readyz`), and Pod Disruption Budgets on workloads.
- Run dry-run validation (`kubectl --dry-run=client`, `helm lint`, `terraform validate`) before applying any infrastructure change.
- Require explicit operator approval or read-only inspection (`conduit serve --read-only`) when inspecting live production clusters.
