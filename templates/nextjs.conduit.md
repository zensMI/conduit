---
project: nextjs-app
skills:
  - nextjs-best-practices
  - react-patterns
  - typescript-pro
  - tailwind-patterns
mcps:
  - filesystem
  - playwright
  - github
boost_tags:
  - nextjs
  - react
  - typescript
  - frontend
extra_skills_paths: []
strict: false
---

# Next.js App Router Project Link

This repository is a TypeScript / Next.js application.

## Engineering Conventions

- Default to React Server Components (`app/`) and add `"use client"` only where browser state, effects, or event handlers are required.
- Validate all Route Handler and Server Action inputs at the boundary (e.g., with Zod) before touching databases or external APIs.
- Keep environment secrets (`process.env.*` without `NEXT_PUBLIC_`) strictly on the server.
- Run typecheck (`tsc --noEmit`), lint, and Playwright smoke tests after UI or routing changes.
