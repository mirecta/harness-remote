# 🛰 harness

Zdieľaná tabuľa taskov a pamäť pre AI agentov (Claude v Zede, Claude Code) naprieč všetkými PC.

- **Projekty a tasky:** kanban so stavmi `todo → in_progress → blocked → review → done`. Tasky majú priority, akceptačné kritériá a závislosti.
- **Claim a lease:** agent si task zoberie a každé volanie mu lease predĺži. Keď PC zmizne, task sa po 30 minútach sám vráti do To do.
- **Obrázky oboma smermi:** ty nahrávaš mockupy cez web (drag & drop alebo Ctrl+V). Agent ich vidí cez `view_attachment` a svoje screenshoty nahráva cez SSH.
- **Otázky:** agent sa opýta, ty dostaneš notifikáciu (ntfy/Telegram) a odpovieš na webe.
- **Review:** schváliš, alebo vrátiš s komentárom a obrázkom.
- **Pamäť:** rozhodnutia (ADR), konvencie, gotchas, glosár a poznámky, globálne aj per projekt, so supersede.
- **Odovzdanie session:** „kde som skončil“, aby si mohol pokračovať na inom PC.
- **Git:** branch per task, odkazy na commity a PR.
- **Prehľad nákladov:** čas práce, tokeny a cena per task.
- **Audit log:** všetko, čo kto spravil.
- **Autonómny worker** (voliteľný): `harness worker` berie tasky označené ⚡ a spúšťa na nich `claude -p` v git worktree.

## Architektúra

```
Zed / Claude Code ──stdio──► ssh server harness mcp --agent <pc>   (MCP, auth = SSH kľúče)
shell agenta ─────────────► ssh server harness upload …            (obrázky)
prehliadač ──HTTPS──► nginx ──► harness serve (127.0.0.1:8890)     (web UI, heslo)
                                  └── /var/lib/harness/{harness.db, files/}
```

Je to jedna Rust binárka. MCP proces a web server zdieľajú tú istú SQLite databázu (WAL).

## Inštalácia na server

```bash
deploy/build.sh            # release build v Dockeri (glibc 2.36 → beží aj na starších systémoch)
deploy/install.sh server   # binárka, systemd, nginx, config
ssh server harness set-password
```

Konfigurácia je v `/etc/harness/config.toml` (pozri `deploy/config.example.toml`), notifikácie v sekcii `[notify]`.

## Pripojenie agenta (každé PC)

Zed, `~/.config/zed/settings.json`:

```json
"context_servers": {
  "harness": { "command": "ssh", "args": ["server", "harness", "mcp", "--agent", "nazov-pc"] }
}
```

Claude Code v termináli:

```bash
claude mcp add --scope user harness -- ssh server harness mcp --agent nazov-pc
```

Do koreňa repa daj súbor `.harness` so slugom projektu (`harness link <slug>` alebo `echo slug > .harness`).
Agent dostane pracovný postup v MCP inštrukciách automaticky: na začiatku `get_context`, potom `claim_task`, `post_progress`, `finish_task` a na konci `write_handoff`.

## Nahrávanie obrázkov

```bash
# agent (nič netreba inštalovať lokálne):
ssh server harness upload --task 12 --name shot.png --caption "nový login" < shot.png
# viac súborov naraz, keď je harness nainštalovaný aj lokálne:
harness upload --remote "ssh server harness" --task 12 a.png b.png
# cez HTTPS s API tokenom (Nastavenia → API tokeny):
curl -H "Authorization: Bearer hrn_…" -F file=@shot.png https://harness.talasek.sk/api/tasks/12/attachments
```

## Autonómny worker

```bash
harness worker --repo ~/git/projekt            # projekt z .harness, beží v slučke
harness worker --repo ~/git/projekt --once     # spracuje jeden task a skončí
```

Berie iba tasky označené ⚡ (`auto`). Pre každý vytvorí worktree `../<repo>-worktrees/task-<id>` na branchi `task/<id>-…`,
spustí `claude -p` s harness MCP a zapíše spotrebu tokenov. Ak agent task nedokončí, worker ho uvoľní.
Predvolený `--permission-mode acceptEdits` vyžaduje, aby povolené príkazy boli v `.claude/settings.json` repa.
`--permission-mode bypassPermissions` použi len v izolovanom prostredí.

## MCP nástroje

| Kategória | Nástroje |
|---|---|
| Kontext | `get_context`, `list_projects`, `create_project` |
| Tasky | `list_tasks`, `get_task`, `create_task`, `update_task`, `set_status`, `add_comment` |
| Práca | `claim_task`, `claim_next`, `post_progress`, `check_criterion`, `finish_task`, `release_task` |
| Človek | `ask_question`, `wait_for_answer` |
| Súbory | `view_attachment` (obrázky vidí agent priamo), `attach_text` |
| Pamäť | `search_memory`, `add_memory`, `update_memory`, `write_handoff` |
| Git a náklady | `link_commit`, `report_usage` |

## Vývoj

```bash
HARNESS_CONFIG=/tmp/hz/config.toml cargo run -- serve
```
