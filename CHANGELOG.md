## Fork

Fuda is a modified version of [Kanzo](https://github.com/emanuele-em/kanzo), under the same AGPL-3.0 license.

### Changes

- Renamed to Fuda: the program is `fuda`, the board runs on port 4243, its data lives in `~/fuda` (or `FUDA_HOME`), and the background service is named after Fuda. ([fuda-archive#2](https://github.com/gidehault/fuda-archive/pull/2))
- Turned off auto-update: `fuda update` and the board no longer install Kanzo releases, and say to rebuild from source instead. ([fuda-archive#2](https://github.com/gidehault/fuda-archive/pull/2))
- Turned off the release, crates.io and resources workflows until the fork publishes releases; CI still checks every pull request. ([fuda-archive#2](https://github.com/gidehault/fuda-archive/pull/2))

### Features

- Custom columns: Settings adds columns between `todo` and `done`, moves them, and deletes them, moving a non-empty column's tasks, from every project, to a column picked first; webhooks waiting for moves into a deleted column are turned off. Every column takes a name, a color and an indicative WIP limit, shown as the whole board's `count/limit` in its header, red once past. `todo`, `doing`, `review` and `done` keep their role for agents and their place; a column's key never changes, so `status:` searches, MCP calls and webhooks keep working after a rename, and `list_projects` lists every key once columns are added. Known limit: `fuda export` leaves out names, colors and WIP limits. ([fuda-archive#6](https://github.com/gidehault/fuda-archive/pull/6))
- File attachments: PDF, TXT, Markdown, CSV, JSON, log, ZIP, Word and Excel files up to 25 MB, on a task or a comment, attached with the paperclip or by drag and drop in the task panel and downloaded under their original name; agents pass them in `files` on `add_comment`, `create_task` and `update_task`, see them in `get_task` and read one with the new `get_attachment`. `fuda sync` carries files up to 5 MB, bigger ones stay on their computer and the board says so. Known limits: a file uploaded but never attached stays on disk, as images do upstream, and over stdio `get_attachment` fails beyond about 12 MB, past rmcp's 16 MB message limit. ([fuda-archive#5](https://github.com/gidehault/fuda-archive/pull/5))
- Images through MCP: `add_comment`, `create_task` and `update_task` take `images`, as base64 `data` with its `mime`, or a `path` from an agent on the same computer (refused over HTTP); `get_task` with `with_images: true` sends up to 5 of the task's images as image content, and the new `get_image` returns one. Images from agents follow the board's rules: PNG, JPEG, GIF or WebP up to 25 MB, now checked against their first bytes, pasted ones too. ([fuda-archive#4](https://github.com/gidehault/fuda-archive/pull/4))
- Webhooks: the board POSTs its events (task created, moved, updated, deleted, comment added) as signed JSON to the addresses set in Settings, filtered by event, project and target column, from one computer per board. ([fuda-archive#3](https://github.com/gidehault/fuda-archive/pull/3))

### Compatibility

- A data folder from upstream Kanzo opens in Fuda unchanged (the file is still `kanzo.db`); upstream Kanzo still opens a Fuda board, ignoring the fork's own `fuda_` tables, which follow their own migration track. ([fuda-archive#2](https://github.com/gidehault/fuda-archive/pull/2))
- Upstream Kanzo ignores the `fuda_attachments` table: it shows neither the files nor their chips, and leaves them in `files/`. ([fuda-archive#5](https://github.com/gidehault/fuda-archive/pull/5))
- Upstream Kanzo ignores the `fuda_columns` table: it shows the board's own columns under their usual names, and a board with tasks in an added column no longer displays correctly there, as it doesn't know that column. ([fuda-archive#6](https://github.com/gidehault/fuda-archive/pull/6))

## 0.4.2

### Bug fixes

- Fixed `kanzo update` and the board's Update button always failing on Windows (thanks @Bortlesboat). ([#43](https://github.com/emanuele-em/kanzo/pull/43))
- Fixed an agent's Kanzo tools no longer answering after an update, when the agent had cancelled a call before it (thanks @JYunth). ([#45](https://github.com/emanuele-em/kanzo/pull/45))
- Fixed agents that never send `initialize`, like clients on MCP 2026-07-28, staying on the old version after an update (thanks @JYunth). ([#50](https://github.com/emanuele-em/kanzo/pull/50))
- `kanzo export` now stops with a message on a computer that has joined another board, instead of quietly writing its own old board (thanks @Suyog007). ([#49](https://github.com/emanuele-em/kanzo/pull/49))
- Fixed the board and sidebar getting shorter, with blank space below, when something like a browser extension adds an empty element to the page (thanks @qinsx2002). ([#51](https://github.com/emanuele-em/kanzo/pull/51))

### Dependencies

- Updated rmcp to 3.9.0 and toml to 1.2.0. ([#44](https://github.com/emanuele-em/kanzo/pull/44))
