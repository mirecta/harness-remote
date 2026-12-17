# 🛰 harnessr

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
- **Worker na PC** (voliteľný): z webu spustíš Claude Code na PC, prehliadaš súbory a robíš commit/push; ⚡ tasky vie robiť sám.

## Architektúra

```
Zed / Claude Code ──stdio──► ssh server harnessr mcp --agent <pc>   (MCP, auth = SSH kľúče)
shell agenta ─────────────► ssh server harnessr upload …            (obrázky)
prehliadač ──HTTPS──► nginx ──► harnessr serve (127.0.0.1:8890)     (web UI, heslo)
                                  └── /var/lib/harnessr/{harnessr.db, files/}
```

Je to jedna Rust binárka. MCP proces a web server zdieľajú tú istú SQLite databázu (WAL).

## Inštalácia na server

```bash
deploy/build.sh            # release build v Dockeri (glibc 2.36 → beží aj na starších systémoch)
deploy/install.sh server   # binárka, systemd, nginx, config
ssh server harnessr set-password
```

Konfigurácia je v `/etc/harnessr/config.toml` (pozri `deploy/config.example.toml`), notifikácie v sekcii `[notify]`.

## Pripojenie agenta (každé PC)

Zed, `~/.config/zed/settings.json`:

```json
"context_servers": {
  "harnessr": { "command": "ssh", "args": ["server", "harnessr", "mcp", "--agent", "nazov-pc"] }
}
```

Claude Code v termináli:

```bash
claude mcp add --scope user harnessr -- ssh server harnessr mcp --agent nazov-pc
```

Do koreňa repa daj súbor `.harnessr` so slugom projektu (`harnessr link <slug>` alebo `echo slug > .harnessr`).
Agent dostane pracovný postup v MCP inštrukciách automaticky: na začiatku `get_context`, potom `claim_task`, `post_progress`, `finish_task` a na konci `write_handoff`.

## Nahrávanie obrázkov

```bash
# agent (nič netreba inštalovať lokálne):
ssh server harnessr upload --task 12 --name shot.png --caption "nový login" < shot.png
# viac súborov naraz, keď je harnessr nainštalovaný aj lokálne:
harnessr upload --remote "ssh server harnessr" --task 12 a.png b.png
# cez HTTPS s API tokenom (Nastavenia → API tokeny):
curl -H "Authorization: Bearer hrn_…" -F file=@shot.png https://harnessr.talasek.sk/api/tasks/12/attachments
```

## Pripojenie projektu: `harnessr init`

V priečinku projektu spusti jediný príkaz, nič sa nevypĺňa ručne:

```bash
cd ~/git/eshop
harnessr join                              # slug a meno odvodí z gitu / priečinka
harnessr join eshop                        # konkrétny projekt (pripojí, alebo založí s týmto slugom)
harnessr join eshop --name "E-shop 2027"   # meno sa použije len pri založení nového projektu
# v Zede: /hssr-join   alebo   /hssr-join eshop
```

Zistí, čo sa dá:
- **slug** z `.harnessr`, inak z názvu repa v `git remote origin`, inak z názvu priečinka;
- projekt na serveri nájde podľa slugu **alebo podľa repo URL** (`git@…` aj `https://…`), a ak neexistuje, **založí ho**
  (meno = priečinok, Repo URL = origin);
- zapíše `.harnessr` a sekciu v `CLAUDE.md` (commitni ich, nech to vedia aj ostatné PC);
- zaregistruje priečinok vo workeri tohto PC (`~/.config/harnessr/projects.toml`, spravuje sa sám) — bežiaci
  worker si ho načíta do pár sekúnd, bez reštartu;
- nainštaluje `/hssr-next`, `/hssr-task`, … a upozorní, ak v Zede chýba harnessr MCP.

Opakované spustenie nič nepokazí. Na ďalšom PC stačí repo naklonovať a v ňom tiež spustiť `harnessr init`.

## Worker na PC: Claude Code z webu, súbory a git

`harnessr worker` beží na PC, kde máš repozitáre. Cez `ssh server harnessr worker-link` sa pripojí na server
a web potom vie:

- **spustiť Claude Code** na tasku alebo projekte (tlačidlo *▶ Spustiť agenta*), s chatom, živými diffmi,
  schvaľovaním povolení, výberom režimu a modelu. Spúšťa Claude Code nainštalovaný
  na PC (`claude`, aspoň 2.1.328); ak tam nie je, použije ten zo Zedu. ACP adaptér berie zo Zedu, inak cez `npx`;
- **prehliadať súbory** repa (strom, zvýraznenie syntaxe, obrázky, markdown, PDF) a odkazovať na ne (`…/files#src/main.rs`);
- **git**: zmeny s diffom, commit, push, história;
- **pokračovať v Zede**: na stránke session je priečinok a `claude --resume <id>`.

Každá session na tasku beží vo vlastnom git worktree `~/harnessr-worktrees/<projekt>/task-<id>` na vetve `task/<id>-…`.
Ako worker komunikuje s Claude Code: [docs/worker-claude-code.md](docs/worker-claude-code.md).
Ručná práca v Zede ostáva bez zmeny. Bez bežiaceho workera sa nič nedeje.

```bash
deploy/build.sh && deploy/install-worker.sh          # na tomto PC (alebo: deploy/install-worker.sh legion)
cd ~/git/projekt && harnessr init                     # pre každý projekt
journalctl --user -u harnessr-worker -f
```

Voliteľný `~/.config/harnessr/worker.toml` (všetko má rozumné predvolené hodnoty):

```toml
# name = "mirotower"        # predvolene hostname
# remote = "ssh server harnessr"
# model = "default"         # predvolený model novej session (default, opus, sonnet, haiku, fable)
[projects]                  # ručné záznamy / prepínač auto; prebíjajú projects.toml
shop = { path = "~/git/eshop", auto = true }   # auto: ⚡ tasky spúšťa sám (acceptEdits, worktree)
```

Kým je online worker s `auto = true`, `claim_next` v Zede ⚡ tasky preskakuje a nechá ich workerovi.

## CLAUDE.md a slash príkazy

`harnessr init` (alebo len `harnessr link <slug>`) zapíše `.harnessr` a do `CLAUDE.md` krátku sekciu medzi
`<!-- harnessr:start -->` a `<!-- harnessr:end -->` (opakované spustenie ju len aktualizuje, zvyšok súboru nemení).
Commitni ju, nech platí na každom PC. Podrobný postup dostane agent aj tak z inštrukcií MCP servera.

Slash príkazy pre Claude Code aj Zed nainštaluje `harnessr commands` do `~/.claude/commands`
(robí to aj `deploy/install-worker.sh`, súbory, ktoré nie sú od harnessu, neprepíše):

| Príkaz | Čo spraví |
|---|---|
| `/hssr-join` | pripojí priečinok k projektu (alebo ho založí) — spustí `harnessr init` |
| `/hssr-next` | zoberie ďalší task z poradia a pracuje na ňom |
| `/hssr-task 12` | pracuje na tasku #12 |
| `/hssr-done` | dokončí aktuálny task: kritériá, commity, screenshoty, súhrn |
| `/hssr-board` | stav projektu: rozrobené, review, blokované, otázky, ďalšie v poradí |
| `/hssr-handoff` | končíš na PC: progres, uvoľnenie taskov, odovzdanie |
| `/hssr-note …` | zapíše rozhodnutie alebo konvenciu do zdieľanej pamäte |

To isté je dostupné aj ako MCP prompts (`/mcp:harnessr:next` v Zede). Funguje aj obyčajná reč:
„zober si ďalší task“, „pracuj na #12“, „čo je rozrobené?“, „končím“.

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
HARNESSR_CONFIG=/tmp/hz/config.toml cargo run -- serve
```
