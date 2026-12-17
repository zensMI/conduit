---
project: python-ai-service
skills:
  - python-pro
  - fastapi-pro
  - pydantic-models-py
  - llm-evaluation
mcps:
  - filesystem
  - postgres
  - fetch
boost_tags:
  - python
  - ai
  - llm
  - fastapi
extra_skills_paths: []
strict: false
---

# Python AI Service Project Link

This repository is a Python AI / LLM service.

## Engineering Conventions

- Use typed Pydantic v2 models for all request/response schemas, tool contracts, and structured LLM outputs.
- Keep blocking I/O and CPU-bound embedding/tokenization work off the main `asyncio` event loop.
- Enforce strict prompt-injection hygiene, token budgets, and structured logging with secret redaction on all model calls.
- Run `pytest` and `ruff check` / `mypy` after every change.
