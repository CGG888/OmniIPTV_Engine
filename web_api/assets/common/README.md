# Shared front-end assets (common)

Rules shared by the `/console` and `/status` pages.

`theme.css` is the single source of truth for the look of both pages:

- **design tokens** — surfaces, ink levels, accents, semantic colours, the four
  raised (`--up-xs/sm/--up/--up-lg`) and four carved (`--in-xs/sm/--in/--in-lg`)
  depth steps, radii, and the font stacks;
- **the reset and the base components that were byte-identical on both pages** —
  `body`, `.wrap`, `header`, `h1`, `.conn`/`.dot`, `footer`, `button`, form fields,
  `.row`, `.note`, `.well`, `.grid`, `.card`, `.panel`, `.counters`, `.empty`,
  `table`, `.badge` + `.b-*`, `.mono`.

Both pages link it **before** their own sheet. Because the shared rules and the
page rules no longer declare the same selectors, CSS source order no longer
affects the result — the "two hand-copied stylesheets drift apart" hazard that
this folder was reserved for is gone. `console.css` / `status.css` keep only what
is unique to their page (tabs, flow diagram, player modal, trend canvases, log
viewer, …).

`theme.css` is embedded by rust-embed like every other file under `assets/`, so it
is served at `/assets/common/theme.css` and **a change needs a rebuild** of the
binary — there is no restart-only hot swap for embedded assets.

> 最后更新：2026-10-11 01:29
