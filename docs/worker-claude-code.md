# Ako worker komunikuje s Claude Code

Worker (`harnessr worker`) beží na PC s repozitármi. Claude Code nespúšťa priamo, ale cez **ACP adaptér**
`claude-agent-acp`, ten istý, ktorý používa Zed. S adaptérom si píše správy JSON-RPC cez stdin a stdout.

## Celá cesta

```
prehliadač
   │  HTTPS: príkazy cez POST, živý chat cez SSE
   ▼
server (harnessr serve, SQLite)
   │  unix socket /var/lib/harnessr/worker.sock
   ▼
harnessr worker-link          (na serveri, spustený cez SSH)
   │  SSH spojenie, otvára ho worker; JSON, jedna správa na riadok
   ▼
harnessr worker               (na PC, systemd user služba)
   │  stdin/stdout, ACP = JSON-RPC 2.0, jedna správa na riadok
   ▼
claude-agent-acp              (adaptér, jeden proces na session)
   │  stdin/stdout, stream-json
   ▼
claude                        (Claude Code nainštalovaný na PC)
   ├─ ssh server harnessr mcp --agent <pc>    nástroje harnessru (tasky, pamäť, otázky)
   └─ harnessr inbox-hook                     po každom nástroji si vyzdvihne správy od teba
```

Na PC netreba otvárať žiadny port, spojenie vždy začína worker.

Adaptér a `claude` riadi worker. MCP server a hook sú opačný smer: tými sa ozýva agent.

## 1. Worker ↔ server

Worker spustí `ssh server harnessr worker-link` a pošle `hello` (meno PC, projekty, bežiace sessions).

| Smer | Správa | Význam |
|---|---|---|
| server → worker | `request` (`id`, `method`, `params`) | urob niečo, napr. `session.start` |
| worker → server | `response` (`id`, `ok`, `data` alebo `error`) | výsledok |
| worker → server | `event` (`session`, `event`) | čo sa deje v session |
| server → worker | `ping`, odpoveď `pong` | každých 30 s; po 95 s ticha sa worker pripojí znova |

Výpadok spojenia agentov nezastaví: bežia vo workeri ďalej a udalosti počkajú na nové spojenie (správa odoslaná
presne vo chvíli výpadku sa môže stratiť). **Reštart workera však jeho sessions ukončí.**

## 2. Spustenie session

`session.start` urobí postupne toto:

1. **Priečinok.** Pre task vytvorí alebo znova použije worktree `~/harnessr-worktrees/<projekt>/task-<id>`,
   inak sa pracuje v hlavnom priečinku projektu.
2. **Adaptér.** Poradie: `acp` z `worker.toml`, najnovší zo Zedu, inak `npx @agentclientprotocol/claude-agent-acp@latest`.
3. **Claude Code.** Nájde `claude` na PC (aspoň 2.1.328) a cestu dá adaptéru v `CLAUDE_CODE_EXECUTABLE`.
   Ak ho nenájde, adaptér použije vlastný. Hľadá sa pri každom štarte, takže aktualizácia sa prejaví v ďalšej session.
   Keď je v `worker.toml` nastavené `acp`, tento krok sa preskočí.
4. **Proces.** Adaptér beží vo vlastnej skupine procesov, aby sa dal ukončiť so všetkým, čo spustil.
   Premenné inej session Claude Code (`CLAUDECODE`, `CLAUDE_CODE_*`…) sa mu neodovzdajú.
5. **ACP `initialize`**: verzia protokolu a podpora formulárov (`elicitation`).
6. **ACP `session/new`**: priečinok, MCP server `harnessr` a hook na správy. Nastavenia repozitára sa nemenia.
7. **Režim povolení a model**: `session/set_mode`, `session/set_config_option`.
8. **Prvý prompt**: `session/prompt`.

Prihlásenie rieši samotný `claude`. Worker žiadny API kľúč nenastavuje ani neposiela.

## 3. Počas práce

### Čo posiela worker agentovi

| Na webe | Metóda workera | ACP |
|---|---|---|
| správa, keď agent nič nerobí | `session.inbox` / `session.prompt` | `session/prompt` |
| správa, keď agent pracuje | `session.inbox` | žiadne, ide cez hook (nižšie) |
| odoslať a prerušiť | `session.inbox` s `interrupt` | `session/cancel`, potom `session/prompt` |
| zrušiť krok | `session.cancel` | `session/cancel` |
| režim povolení | `session.mode` | `session/set_mode` |
| model, effort a podobne | `session.model`, `session.config` | `session/set_config_option` |
| povoliť / zamietnuť | `session.permission` | odpoveď na `session/request_permission` |
| odpoveď na otázku | `session.elicit` | odpoveď na `elicitation/create` |
| ukončiť session | `session.stop` | žiadne, ukončia sa procesy |

### Čo posiela agent workeru

| ACP | Udalosť pre web | Význam |
|---|---|---|
| `session/update` | `update` | text, premýšľanie, nástroje, diffy |
| `session/request_permission` | `permission` | agent stojí a čaká na povolenie |
| `elicitation/create` | `elicitation` | agent sa pýta (jedna alebo viac otázok) |
| odpoveď na `session/prompt` | `turn_end` | krok skončil |

Text prichádza po kúskoch. Worker ich spája a posiela po krátkej pauze (150 ms), server každú udalosť uloží do databázy
a pošle otvoreným chatom. Preto chat po obnovení stránky nezmizne.

Na iné požiadavky adaptéra worker odpovie, že ich nepodporuje. Súbory a terminál teda nerobí worker,
ale Claude Code vlastnými nástrojmi.

## 4. Správa pracujúcemu agentovi

Nový prompt by sa do rozrobeného kroku nedostal, preto ide správa cez hook `PostToolUse`:

1. Worker si správu odloží do fronty tejto session.
2. Claude Code po každom nástroji spustí `harnessr inbox-hook --socket … --session …`.
3. Hook sa cez lokálny socket `$XDG_RUNTIME_DIR/harnessr-inbox-<pc>.sock` (len pre tvojho používateľa) opýta na správy.
4. Vypíše ich ako `additionalContext` a Claude Code ich pridá agentovi, označené 📨. Agent sa nezastaví.
5. Ak už agent žiadny nástroj nepoužije, worker mu správy dá po skončení kroku ako nový prompt.

Dlhý príkaz správu zdrží, kým neskončí. Nedoručenú správu sa dá v chate zmazať.

## 5. Nástroje harnessru

Claude Code si sám spustí MCP server `ssh server harnessr mcp --agent <pc>`. Cez neho číta task, hlási postup,
pýta sa, otvára obrázky a odovzdáva prácu. Ide to **mimo workera**, vlastným SSH spojením.

Worker tieto volania iba vidí v `session/update`. Keď agent úspešne zavolá `claim_task` alebo `claim_next`,
server podľa toho presunie session na nový task.

## 6. Ukončenie

`session.stop` zruší čakajúce povolenia, pošle celej skupine procesov (aj ich potomkom) `SIGTERM` a po 2 sekundách
`SIGKILL`. Ak adaptér skončí sám, worker uprace po ňom a pošle `ended` s posledným výpisom z jeho stderr.

Rozhovor ostáva na PC v Claude Code, dá sa v ňom pokračovať cez `claude --resume <id>` (na stránke session).

## Keď niečo nefunguje

```bash
systemctl --user status harnessr-worker      # strom procesov: ssh, claude-agent-acp, claude
journalctl --user -u harnessr-worker -f      # spojenie, použitý claude a adaptér
```

## Kde je to v kóde

| Súbor | Obsah |
|---|---|
| `src/acp.rs` | spustenie adaptéra, JSON-RPC, povolenia, ukončenie |
| `src/worker.rs` | spojenie so serverom, `session_start`, `prompt`, fronta správ a hook |
| `src/hub.rs` | serverová strana: požiadavky na worker, udalosti, odovzdanie taskov |
| `src/web/agent.rs`, `static/workspace.js` | API a chat v prehliadači |
