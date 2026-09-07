# Shared front-end assets (common)

Reserved for rules/utilities shared by the `/console` and `/status` pages.

Current state: both pages are served as independent documents and keep their own
`console.css` / `status.css` verbatim (byte-identical rendering with the previous
inline `<style>` blocks). A real theme normalization (shared tokens/components in
this folder, wired into both pages) changes CSS source order and therefore needs a
visual verification pass on a real device after a CI build before it can land —
tracked in `tasks/todo.md`.