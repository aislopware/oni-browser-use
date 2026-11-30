# Tool guide

[Obu README](../README.md) · [Setup](setup.md) · [Architecture](architecture.md)

MCP exposes exactly five tools. The CLI uses the same handlers and adds shell-friendly shortcuts such as `nav`. Run `obu help --json` for the installed binary's schemas or `obu help act --json` for the action catalog.

## Act

Target a control by ref, selector, label, text, or coordinates. Use a fresh ref after navigation or a tab switch. Open shadow roots are covered by selector matching. When equally ranked matches are returned, use a ref, a unique selector, or a one-based `nth`.

| Goal | MCP action or option |
|---|---|
| Open or revisit a page | `navigate`, `back`, `forward`, `reload` |
| Interact with controls | `click` (`button`, `double`/`click_count`, `modifiers`), `drag`, `check`/`uncheck`, `type` (`append`), `fill`, `clear`, `select`, `press` |
| Inspect a live value | `read` with `format: "json"` for control values and options |
| Reveal or wait for content | `hover`, `scroll` (`direction`, target `ref`/`selector`), `wait` (`text-gone`, `selector-gone`, `element-gone`, `url-change`, `network-idle`) |
| Work with files | `upload` (single or `paths` array, hidden dropzones, label addressing), `download`, `pdf` |
| Read across a list | `collect` for scrolling lists (supports `format: "json"` and `block`), `paginate` for a Next control |
| Run page scripts | `eval` (supports top-level `await`, `ref`/`selector`, `format: "json"`) |
| Combine a fixed series | `batch`; use `run` for branches, loops, and `save_as`/`{{var}}` interpolation |

```sh
obu act click --text 'Continue'
obu act click --selector '#item' --button right
obu act drag --selector '#card' --to-selector '#done'
obu act check --label 'Accept terms'
obu act scroll down
obu act read --label 'Country' --format json
obu act wait text-gone 'Loading...'
```

Use `url` (and optional `block`) on supported actions to navigate before interacting. Targeted key presses check focus and only activate a background tab; `press` supports `F1`–`F12` and macOS editing chords (`Meta+a`/`c`/`v`/`x`/`z`/`Shift+z`). `type` with `append: true` appends without clearing, fails fast on `readonly` fields, and drives range sliders, color pickers, and date/time inputs natively. `check` and `uncheck` are idempotent on native and ARIA checkboxes/switches. `drag` drags from any element or coordinates to any destination element (including non-button cards and dropzones) or coordinates with biometric pointer motion. An accepted click or submit dispatches once, even if the DOM stays quiet. If a disconnect makes a mutation's outcome unknown, inspect its destination before sending another action. Navigation failures caused by empty-body HTTP error responses report the exact status code, reason, and `Retry-After` header when present; landed 4xx/5xx pages attach an `http:` notice. `fill` fields accept optional `nth` and `role`, and `submit` accepts refs, text, or `selector=`/`ref=`/`text=` prefixes.

`read` inspects live control values, including toggle state and select labels. Large results can be offloaded. Select choices report their bound when clipped. An upload resolves hidden `<input type="file">` dropzones, accepts multiple files via `paths`, and verifies delivery in the page. A popup opened by a click or `eval` reports its tab ID. Switch tabs explicitly before acting in it.

`paginate` takes a Next target such as `text=Next`, an extraction mode, and a page cap, forwarding `nth`/`role` and reporting live URLs. `collect` scrolls a list (falling back to nested scrollable containers when the window does not scroll), honors `block` and `format: "json"`, and deduplicates the records it observes. `download` saves a browser attachment by default (honoring `timeout` and deduplicating conflicting filenames). For an HTTP response body without browser credentials, use `body: true` (32 MiB max, respects `timeout`).

`slim: true` requests verdict-only output for successful input actions. It can be inherited by batch or run steps. Explicit reads and failures keep their detail. Batch stops on the first runtime error.

## See

| Read | MCP options |
|---|---|
| List controls and their refs | `mode: "model"` (default), optional `filter` |
| Read main text | `mode: "content"` |
| Scan headings | `mode: "outline"` |
| Find text or inspect a subtree | `find`, `scope` |
| Extract records | `extract: "auto"`, `"links"`, `"forms"`, or `"json"` with a template |
| Inspect changes or logs | `changes: true`, `logs: "console"`, `"network"`, or `"xhr"` |

```sh
obu see content https://example.com
obu see model --json
obu see extract links --json
```

Pass `url` (and optional `block`) on `see` to navigate and read/extract in a single call. The model can fold navigation/footer items and list omitted controls by role. Use `filter` to narrow a crowded page. Auto extraction has site-aware paths for Reddit, X, GitHub (repos, issues, PRs, releases, search), Hacker News (stories and comment threads), YouTube (search, feeds, watch pages), Google/DuckDuckGo/Bing search, Stack Overflow/Stack Exchange, Wikipedia, Amazon search, arXiv/PyPI/npm/crates.io, products, and schema.org JSON-LD detail pages. A partial thread carries completeness and fallback information. `preview: true` shows an auto extraction's detected fields before you request rows.

`logs: "xhr"` lists the deduplicated fetch/XHR endpoints a page called — method, status, the full URL with its query intact, and request header names only — with failures first. `format: "json"` returns structured JSON for `extract`, `artifact`, `changes`, `find`, and all `logs` (`console`, `network`, `xhr`); `clear: true` empties the selected log ring, and reads past 30 endpoints (or 12 KB in JSON mode) offload to an artifact.

Large reads give an artifact path and a paging receipt. With `see artifact="<path>"`, character paging returns JSON envelopes with a `data` string. Join the strings before parsing the payload. For JSON arrays, `items: true` pages complete rows using row offsets. Follow `next_offset` until null. JSON notices can wrap a result as `{data,note}`.

## State

| Area | Operations |
|---|---|
| Tabs | `tabs`, `open-tab`, `switch-tab`, `close-tab` |
| Cookies | `cookies`, `set-cookie`, `del-cookie` |
| Web storage | `ls`, `ss`, `set-ls`, `set-ss`, `rm-ls`, `rm-ss` |
| Named sessions | `save`, `load` |
| Resources and output | `block`, `compress` |

```sh
obu state tabs
obu state open-tab https://example.com
obu state compress status
```

Named sessions save cookies and storage. Return to the saved origin before loading, then reload as needed. Cookie and storage reads keep full values, using artifacts for large results. Treat browser profiles, named sessions, and artifacts as private. An empty string is a valid explicit value for a storage write.

## Run

Use `act batch` for a straight sequence. Use `run` for conditions, loops, or reads and tab changes in the same plan. For example, save these steps in `steps.json`.

```json
[
  {"action":"navigate","url":"https://example.com"},
  {"action":"wait","condition":"element","text":"Example Domain","timeout":10},
  {"action":"see","mode":"content"}
]
```

```sh
obu run @steps.json
```

For MCP, wrap the array in a `steps` field. Plans validate every static step before the first effect, including unchosen branches. A plan accepts up to 1,000 static steps and 32 nesting levels. A `while` requires a test and step array and accepts a maximum of 100 iterations. `optional: true` allows a runtime failure to be recorded and execution to continue locally. `save_as: "<name>"` captures a step's returned value (e.g. from `eval`, `read`, or `see`) so later steps can interpolate `{{name}}` into string parameters without an extra round-trip. Completed actions remain in effect if a later step stops.

For machine output, MCP `format: "json"` on `run` reports overall `completed` or `stopped` status with one-based top-level steps and their outcomes. Set formats on individual reads when you also need structured step data. CLI `--json` controls the outer command envelope.

## Vision

```sh
obu vision --marks --json
obu vision file:///tmp/deck.html --size 1920x1080@2 --out slide.png
obu vision example.com --full --out page.webp --quality 75
obu vision --ref e12
```

MCP returns an image block (`png`, `jpeg`, or `webp`). The CLI saves the image with the matching extension and reports `image_path`. Use `format` and `quality` to shrink screenshots, `ref`/`selector` to crop to a single element, and `marks: true` to overlay numbered ref badges. Use `see` when text and element refs suffice.

| Field | CLI | Effect |
| --- | --- | --- |
| `url` | first argument | Opens the page before the capture. With `size` the page loads at that size, so a page already open at this address is reloaded; leave `url` out to capture the page as it stands. |
| `path` | `--out` | Writes the image to this `.png`, `.jpg`/`.jpeg` or `.webp` file and returns the path (with the pixel size, for a PNG). Without `format`, the extension picks it; a `format` the extension contradicts is refused. MCP sends no image block then. Missing folders are created; an existing file is replaced, and a symlink there is replaced rather than followed. A relative CLI path is read from the directory the command runs in. |
| `full` | `--full` | Captures the whole page. A page larger than Chrome can draw in one image (16,384 output pixels on a side, 40 megapixels in all) is cut there, and the result says so. |
| `size` | `--size` | `WxH` in CSS pixels, 16 to 8192 each (on a zoomed page, the pixels its window is measured in: the image is still `WxH`). The viewport is set for this capture and handed back after it, so the page sees a resize. `@scale` (0.25 to 4) multiplies the output pixels, up to 16,384 on a side and 40 megapixels in all: `1440x900@2` gives a 2880x1800 image on any display. The page sees 2 as its `devicePixelRatio` where the browser takes the scale; a host that keeps its own ratio, such as a page Onicode's Browser panel runs without a window, scales the image instead. Without `@scale` the image is `WxH` pixels. If the browser returns another size, the result says which. |
| `format` | `--format` | `png` (default), `jpeg` or `webp`. |
| `quality` | `--quality` | 1 to 100, for `jpeg` and `webp`. |
| `ref` / `selector` | `--ref` / `--selector` | Crops to one element of the main document, scrolled into view first. Not with `full`. |

A `run` step `{"action":"vision", ...}` takes the same fields and always saves to a file, which makes a set of captures one call:

```json
[
  {"action": "vision", "url": "file:///tmp/deck.html#1", "size": "1920x1080", "path": "/tmp/shots/1.png"},
  {"action": "vision", "url": "file:///tmp/deck.html#2", "size": "1920x1080", "path": "/tmp/shots/2.png"}
]
```

## CLI results and lifetime

The CLI uses a persistent daemon by default. `--no-daemon` runs a single command with its own browser. With the `--json` flag, stdout contains one object with `ok`, `is_error`, and `text`, plus `image_path` for a saved screenshot. Exit codes are 0 for success, 1 for execution failure, and 2 for usage errors. Logs go to stderr.

`obu stop` shuts down its owned daemon/browser. A running daemon retains its launch settings, so stop it after changing browser configuration. For an independently running debug browser, use the attach workflow described in [Browser modes](browser-modes.md).
