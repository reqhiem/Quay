---
name: triage
description: Turn a request, bug report or idea into well-formed GitHub issues for this repo. Use when the user says "triage", "create an issue", "file an issue", or "turn this into issues".
---

# Triage

Turn a request into GitHub issues the way this repo writes them. Look at #34, #59, #61 and #62 for the style.

1. **Duplicates.** Search open and closed issues (`gh issue list --state all --search ...`) before writing anything. Link related ones instead of repeating them.
2. **Read the code** the request touches. Separate what the code explains from what still needs reproducing, and say which is which. Never guess a root cause.
3. **Write each issue** on `.github/ISSUE_TEMPLATE/issue.md` (What / Why / Done when). Title `type(scope): subject`, existing labels only (`gh label list`), English, no AI attribution. One logical change per issue; split otherwise.
4. **Pin the edges.** List edge cases and out-of-scope items so the implementer doesn't have to decide them.
5. **Order.** Note dependencies between issues (design before code, blockers, follow-ups) in each issue.

## UI changes: Figma first

Any change that touches UI goes to Figma before code. The issue's first Done-when item is **Figma first**, listing the screens and states to design, and linking:

- UI Kit: https://www.figma.com/design/3nfRcCYOmXgRIihhvSRt7t/Quay?node-id=1-2 — reuse or add components here first.
- Views: https://www.figma.com/design/3nfRcCYOmXgRIihhvSRt7t/Quay?node-id=8-22 — screens built only from kit instances.

The design covers states (empty, loading, error), keyboard and accessibility, and componentization, following `gpui-kit-design-guides`. Design work goes to a design agent; the code issue is blocked by it.
