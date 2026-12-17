---
project: go-service
skills:
  - golang-pro
  - go-concurrency-patterns
  - grpc-golang
mcps:
  - git
  - filesystem
  - postgres
boost_tags:
  - go
  - golang
  - grpc
  - backend
extra_skills_paths: []
strict: false
---

# Go Service Project Link

This repository is a Go service (`go.mod`).

## Engineering Conventions

- Pass `context.Context` as the first parameter of all I/O, RPC, and database functions and respect cancellation/deadlines.
- Wrap errors with `%w` (`fmt.Errorf`) and avoid ignoring returned errors.
- Guard every goroutine lifecycle with explicit `errgroup` / `sync.WaitGroup` or cancellation channels to prevent leaks.
- Verify changes with `go test -race ./...` and `go vet ./...`.
