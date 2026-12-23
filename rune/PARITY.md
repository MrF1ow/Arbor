# Parity list

One row per item of the v0.6.3 UI inventory ([docs/ui-inventory.md](docs/ui-inventory.md)), numbered as there.
`app/tests/parity_list.rs` reads the inventory and this table: every ported inventory id needs a row, and every
proof name must match a `fn` under `rune/` or a scene.

- **phase** is the phase that builds the item's screen. That phase splits a long item (one that names more than one
  action) into sub-rows like `U2.19.3`, one per action, and fills its proof.
- **proof** is `pending`, or the names of the tests or scenes that prove the item, separated by `, `.
  A scene is named after its frame (`today`, `today-dark`). `pending` passes until every row has to be filled.
- **U3.6** has one sub-row per key: the inventory line's `;` parts are U3.6.1 to U3.6.7, and a key the line folds
  into one part but that acts on two screens gets its own later row (U3.6.8). Every row goes in this one table.
- U2.32, U4 and U6 have no rows: U2.32 is not ported and U4 and U6 list no items.

| id | item | phase | proof |
|---|---|---|---|
| U1.1 | Today, or First run with no library, and the settings read error | P5 | pending |
| U1.2 | First run | P5 | pending |
| U1.3 | Library Ask | P9 | pending |
| U1.4 | Jobs | P7 | pending |
| U1.5 | Settings | P11 | pending |
| U1.6 | Class workspace | P6 | pending |
| U1.7 | The `prompt` deep link | P9 | pending |
| U2.1 | Top bar | P4 | pending |
| U2.2 | Sidebar | P5 | pending |
| U2.3 | Sidebar state | P4 | pending |
| U2.4 | Status pill and its menu | P4 | pending |
| U2.5 | Log drawer | P4 | pending |
| U2.6 | Toasts | P4 | pending |
| U2.7 | Sync-conflict banner and dialog | P7 | pending |
| U2.8 | Today | P5 | pending |
| U2.9 | First run actions | P5 | pending |
| U2.10 | Lecture column | P6 | pending |
| U2.11 | Class tabs | P6 | pending |
| U2.12 | Selection tray | P6 | pending |
| U2.13 | Voice prompt button | P6 | pending |
| U2.14 | Narrow class workspace | P6 | pending |
| U2.15 | Add files | P7 | pending |
| U2.16 | No digests yet | P6 | pending |
| U2.17 | Read | P6 | pending |
| U2.18 | Overview | P6 | pending |
| U2.19 | Cards | P8 | pending |
| U2.20 | Quiz | P8 | pending |
| U2.21 | Map | P10 | pending |
| U2.22 | Ask | P9 | pending |
| U2.23 | Jobs | P7 | pending |
| U2.24 | Update review dialog | P7 | pending |
| U2.25 | Same-name dialog | P7 | pending |
| U2.26 | Search | P4 | pending |
| U2.27 | Settings › General | P11 | pending |
| U2.28 | Settings › Provider | P11 | pending |
| U2.29 | Settings › Library | P11 | pending |
| U2.30 | Settings › Sync | P11 | pending |
| U2.31 | Settings › Shortcuts | P11 | pending |
| U3.1 | Global keys | P4 | pending |
| U3.2 | Cards keys | P8 | pending |
| U3.3 | Quiz keys | P8 | pending |
| U3.4 | Map keys | P10 | pending |
| U3.5 | Composer keys | P9 | pending |
| U3.6.1 | Range box Enter and Esc | P7 | pending |
| U3.6.2 | Add class Enter and Esc | P5 | pending |
| U3.6.3 | Rename lecture dialog Enter | P6 | pending |
| U3.6.4 | Log handle ↑ and ↓ (Shift for bigger steps) | P4 | pending |
| U3.6.5 | Base URL Enter | P11 | pending |
| U3.6.6 | Search arrows, Enter and Esc | P4 | pending |
| U3.6.7 | Dialogs Esc | P5 | pending |
| U3.6.8 | Rename chat dialog Enter | P9 | pending |
| U5.1 | Job events | P7 | pending |
| U5.2 | Follow-ups after an Update | P3 | pending |
| U5.3 | Auto-update on file changes and after Add files | P3 | pending |
| U5.4 | Auto-naming | P3 | pending |
| U5.5 | Job-finished refresh | P5 | pending |
| U5.6 | The chat runner | P9 | pending |
| U5.7 | The grade queue | P8 | pending |
| U5.8 | Provider choice and the sign-in check | P3 | pending |
| U5.9 | Library switching | P5 | pending |
