//! UI translations: English, Slovak, Czech.

use std::collections::HashMap;
use std::sync::OnceLock;

pub const LANGS: &[(&str, &str)] = &[("sk", "SK"), ("cs", "CZ"), ("en", "EN")];
pub const DEFAULT: &str = "en";

tokio::task_local! {
    /// Language of the request being handled (set by the web middleware).
    pub static LANG: &'static str;
}

pub fn current() -> &'static str {
    LANG.try_with(|l| *l).unwrap_or(DEFAULT)
}

pub fn normalize(code: &str) -> Option<&'static str> {
    let c = code.trim().to_ascii_lowercase();
    let c = c.split(['-', '_']).next().unwrap_or("");
    LANGS.iter().map(|(l, _)| *l).find(|l| *l == c)
}

/// Picks a language from an Accept-Language header.
pub fn from_accept_language(h: &str) -> Option<&'static str> {
    h.split(',').filter_map(|part| normalize(part.split(';').next().unwrap_or(""))).next()
}

/// (key, en, sk, cs)
const TABLE: &[(&str, &str, &str, &str)] = &[
    // navigation / common
    ("nav.overview", "Overview", "Prehľad", "Přehled"),
    ("nav.global_memory", "Global memory", "Globálna pamäť", "Globální paměť"),
    ("nav.activity", "Activity", "Aktivita", "Aktivita"),
    ("nav.settings", "Settings", "Nastavenia", "Nastavení"),
    ("nav.desktops", "Machines", "Počítače", "Počítače"),
    ("mach.title", "Machines", "Počítače", "Počítače"),
    ("mach.hint", "Add the project to another machine: an existing checkout at the path is joined, otherwise the repo is cloned there. It runs as the user the machine's worker runs as.", "Pridaj projekt na ďalší počítač: ak na ceste už je checkout, pripojí sa, inak sa tam repo naklonuje. Beží pod používateľom, pod ktorým beží worker na danom počítači.", "Přidej projekt na další počítač: pokud na cestě už je checkout, připojí se, jinak se tam repo naklonuje. Běží pod uživatelem, pod kterým běží worker na daném počítači."),
    ("mach.path", "Folder", "Priečinok", "Složka"),
    ("mach.as_user", "as user", "ako používateľ", "jako uživatel"),
    ("mach.add", "Add to this machine", "Pridať na tento počítač", "Přidat na tento počítač"),
    ("mach.running", "working… (cloning can take a while)", "pracujem… (klonovanie môže chvíľu trvať)", "pracuji… (klonování může chvíli trvat)"),
    ("mach.done", "Done", "Hotovo", "Hotovo"),
    ("mach.reload", "Reload page", "Obnoviť stránku", "Obnovit stránku"),
    ("mach.offline", "The machine is offline — its worker must be running.", "Počítač je offline – musí na ňom bežať worker.", "Počítač je offline – musí na něm běžet worker."),
    ("mach.none", "No machines yet. Install the worker on a PC first (deploy/install-worker.sh).", "Zatiaľ žiadne počítače. Najprv na PC nainštaluj workera (deploy/install-worker.sh).", "Zatím žádné počítače. Nejprve na PC nainstaluj workera (deploy/install-worker.sh)."),
    ("mach.added_event", "Project added on machine", "Projekt pridaný na počítač", "Projekt přidán na počítač"),
    ("rdp.login_hint", "Log in with the account of the remote machine. The password goes encrypted to the machine; harnessr does not store it.", "Prihlás sa účtom na vzdialenom počítači. Heslo ide šifrovane na počítač, harnessr ho neukladá.", "Přihlas se účtem na vzdáleném počítači. Heslo jde šifrovaně na počítač, harnessr ho neukládá."),
    ("rdp.user", "User", "Používateľ", "Uživatel"),
    ("rdp.password", "Password", "Heslo", "Heslo"),
    ("rdp.connect", "Connect", "Pripojiť", "Připojit"),
    ("rdp.connecting", "connecting…", "pripájam…", "připojuji…"),
    ("rdp.closed", "Disconnected", "Odpojené", "Odpojeno"),
    ("rdp.clip_got", "📋 copied from the remote machine", "📋 skopírované zo vzdialeného počítača", "📋 zkopírováno ze vzdáleného počítače"),
    ("rdp.paste", "Send clipboard", "Poslať schránku", "Poslat schránku"),
    ("rdp.paste_prompt", "Text for the remote clipboard:", "Text do schránky vzdialeného počítača:", "Text do schránky vzdáleného počítače:"),
    ("rdp.scale", "Fit / 1:1", "Prispôsobiť / 1:1", "Přizpůsobit / 1:1"),
    ("rdp.fullscreen", "Full screen", "Celá obrazovka", "Celá obrazovka"),
    ("rdp.disconnect", "Disconnect", "Odpojiť", "Odpojit"),
    ("desk.title", "Machines and remote desktops", "Počítače a vzdialené plochy", "Počítače a vzdálené plochy"),
    ("desk.unlocked", "Desktops unlocked", "Plochy odomknuté", "Plochy odemčené"),
    ("desk.locked", "Desktops locked (code needed)", "Plochy zamknuté (treba kód)", "Plochy zamčené (je třeba kód)"),
    ("desk.need_totp", "Remote desktops need two-factor authentication. Turn it on in Settings first.", "Vzdialené plochy vyžadujú dvojfaktorové overenie. Najprv si ho zapni v Nastaveniach.", "Vzdálené plochy vyžadují dvoufázové ověření. Nejdřív si ho zapni v Nastavení."),
    ("desk.rdp_on", "Remote desktop on port", "Vzdialená plocha na porte", "Vzdálená plocha na portu"),
    ("desk.no_rdp", "No RDP server is running on this machine.", "Na tomto počítači nebeží RDP server.", "Na tomto počítači neběží RDP server."),
    ("desk.open", "Open desktop", "Otvoriť plochu", "Otevřít plochu"),
    ("desk.pc", "machine", "počítač", "počítač"),
    ("desk.native_hint", "With a native RDP client from any machine:", "S natívnym RDP klientom z ľubovoľného počítača:", "S nativním RDP klientem z libovolného počítače:"),
    ("desk.unavailable", "This machine is offline or has no remote desktop.", "Tento počítač je offline alebo nemá vzdialenú plochu.", "Tento počítač je offline nebo nemá vzdálenou plochu."),
    ("mfa.title", "Two-factor verification", "Dvojfaktorové overenie", "Dvoufázové ověření"),
    ("mfa.hint", "Enter the 6-digit code from your authenticator app. It unlocks remote desktops in this browser for 12 hours.", "Zadaj 6-miestny kód z overovacej aplikácie. Odomkne vzdialené plochy v tomto prehliadači na 12 hodín.", "Zadej 6místný kód z ověřovací aplikace. Odemkne vzdálené plochy v tomto prohlížeči na 12 hodin."),
    ("mfa.code_ph", "6-digit code", "6-miestny kód", "6místný kód"),
    ("mfa.verify", "Verify", "Overiť", "Ověřit"),
    ("mfa.wrong", "Wrong or already used code.", "Nesprávny alebo už použitý kód.", "Nesprávný nebo už použitý kód."),
    ("mfa.too_many", "Too many wrong codes. Try again in 5 minutes.", "Priveľa nesprávnych kódov. Skús znova o 5 minút.", "Příliš mnoho nesprávných kódů. Zkus to znovu za 5 minut."),
    ("set.totp", "Two-factor authentication (remote desktops)", "Dvojfaktorové overenie (vzdialené plochy)", "Dvoufázové ověření (vzdálené plochy)"),
    ("set.totp_hint", "Protects remote desktops with a code from an authenticator app (Google Authenticator, Aegis, 1Password…). Desktops stay locked until it is on.", "Chráni vzdialené plochy kódom z overovacej aplikácie (Google Authenticator, Aegis, 1Password…). Kým nie je zapnuté, plochy sú zamknuté.", "Chrání vzdálené plochy kódem z ověřovací aplikace (Google Authenticator, Aegis, 1Password…). Dokud není zapnuté, plochy jsou zamčené."),
    ("set.totp_enable", "Turn on two-factor", "Zapnúť dvojfaktor", "Zapnout dvoufázové ověření"),
    ("set.totp_scan", "Scan the QR code in your authenticator app and enter the code it shows.", "Naskenuj QR kód v overovacej aplikácii a zadaj kód, ktorý ukáže.", "Naskenuj QR kód v ověřovací aplikaci a zadej kód, který ukáže."),
    ("set.totp_manual", "Or enter the key manually:", "Alebo zadaj kľúč ručne:", "Nebo zadej klíč ručně:"),
    ("set.totp_confirm", "Confirm", "Potvrdiť", "Potvrdit"),
    ("set.totp_on", "Two-factor is on. Remote desktops ask for a code (valid 12 h per browser).", "Dvojfaktor je zapnutý. Vzdialené plochy pýtajú kód (platí 12 h v danom prehliadači).", "Dvoufázové ověření je zapnuté. Vzdálené plochy chtějí kód (platí 12 h v daném prohlížeči)."),
    ("set.totp_disable", "Turn off", "Vypnúť", "Vypnout"),
    ("nav.logout", "Log out", "Odhlásiť", "Odhlásit"),
    ("common.cancel", "Cancel", "Zrušiť", "Zrušit"),
    ("common.save", "Save", "Uložiť", "Uložit"),
    ("common.add", "Add", "Pridať", "Přidat"),
    ("common.create", "Create", "Vytvoriť", "Vytvořit"),
    ("common.back", "back", "späť", "zpět"),
    ("common.error", "Error", "Chyba", "Chyba"),
    ("common.you", "you", "ty", "ty"),
    ("common.system", "system", "systém", "systém"),
    ("common.done_of", "done", "hotovo", "hotovo"),
    ("common.name", "Name", "Názov", "Název"),
    ("common.description", "Description", "Popis", "Popis"),
    ("common.priority", "Priority", "Priorita", "Priorita"),
    ("common.filter", "Filter", "Filtrovať", "Filtrovat"),
    ("common.revoke", "revoke", "zrušiť", "zrušit"),
    ("common.edit", "edit", "upraviť", "upravit"),
    ("common.global", "global", "globálne", "globálně"),
    ("common.yes", "yes", "áno", "ano"),
    ("common.no", "no", "nie", "ne"),
    ("common.running", "running", "beží", "běží"),
    ("common.answer", "Answer", "Odpovedať", "Odpovědět"),
    ("common.answer_ph", "Answer…", "Odpoveď…", "Odpověď…"),
    ("drop.hint", "📎 Drop images here, paste with Ctrl+V or click", "📎 Pretiahni obrázky sem, vlož cez Ctrl+V alebo klikni", "📎 Přetáhni obrázky sem, vlož přes Ctrl+V nebo klikni"),
    // statuses, priorities, kinds
    ("st.todo", "To do", "Na spracovanie", "K řešení"),
    ("st.in_progress", "In progress", "Rozpracované", "Rozpracováno"),
    ("st.blocked", "Blocked", "Blokované", "Blokováno"),
    ("st.review", "Review", "Na kontrolu", "Ke kontrole"),
    ("st.done", "Done", "Hotové", "Hotovo"),
    ("st.cancelled", "Cancelled", "Zrušené", "Zrušeno"),
    ("prio.0", "urgent", "urgentné", "urgentní"),
    ("prio.1", "high", "vysoká", "vysoká"),
    ("prio.2", "normal", "normálna", "normální"),
    ("prio.3", "low", "nízka", "nízká"),
    ("mk.decision", "Decision", "Rozhodnutie", "Rozhodnutí"),
    ("mk.convention", "Convention", "Konvencia", "Konvence"),
    ("mk.gotcha", "Gotcha", "Pozor na", "Pozor na"),
    ("mk.glossary", "Glossary", "Glosár", "Glosář"),
    ("mk.note", "Note", "Poznámka", "Poznámka"),
    ("ev.created", "created", "vytvorené", "vytvořeno"),
    ("ev.comment", "comment", "komentár", "komentář"),
    ("ev.progress", "progress", "progres", "postup"),
    ("ev.status", "status", "stav", "stav"),
    ("ev.claim", "claim", "prevzaté", "převzato"),
    ("ev.release", "release", "uvoľnené", "uvolněno"),
    ("ev.question", "question", "otázka", "otázka"),
    ("ev.answer", "answer", "odpoveď", "odpověď"),
    ("ev.review", "review", "review", "review"),
    ("ev.handoff", "handoff", "odovzdanie", "předání"),
    ("ev.commit", "commit", "commit", "commit"),
    ("ev.memory", "memory", "pamäť", "paměť"),
    ("ev.usage", "usage", "spotreba", "spotřeba"),
    ("ev.edited", "edited", "upravené", "upraveno"),
    // time
    ("time.now", "just now", "práve teraz", "právě teď"),
    ("time.soon", "in a moment", "o chvíľu", "za chvíli"),
    ("time.ago", "{n} {u} ago", "pred {n} {u}", "před {n} {u}"),
    ("time.in", "in {n} {u}", "o {n} {u}", "za {n} {u}"),
    ("time.d", "d", "d", "d"),
    // login
    ("login.title", "Log in", "Prihlásenie", "Přihlášení"),
    ("login.password", "Password", "Heslo", "Heslo"),
    ("login.submit", "Log in", "Prihlásiť", "Přihlásit"),
    ("login.wrong", "Wrong password", "Nesprávne heslo", "Špatné heslo"),
    ("login.no_password", "No password set yet. On the server run:", "Heslo ešte nie je nastavené. Na serveri spusti:", "Heslo ještě není nastavené. Na serveru spusť:"),
    // dashboard
    ("dash.waiting", "Waiting for you", "Čaká na teba", "Čeká na tebe"),
    ("dash.in_review", "In review", "Na kontrolu", "Ke kontrole"),
    ("dash.projects", "Projects", "Projekty", "Projekty"),
    ("dash.new_project", "+ New project", "+ Nový projekt", "+ Nový projekt"),
    ("dash.slug_ph", "slug (e.g. my-app) — also goes into .harnessr", "slug (napr. moja-appka) — aj do súboru .harnessr", "slug (např. moje-appka) — i do souboru .harnessr"),
    ("dash.repo_ph", "Git repo URL (optional)", "Git repo URL (voliteľné)", "Git repo URL (volitelné)"),
    ("dash.desc_ph", "Project description (markdown)", "Popis projektu (markdown)", "Popis projektu (markdown)"),
    ("dash.no_projects", "No projects yet. Create one, or let an agent do it (create_project).", "Zatiaľ žiadne projekty. Vytvor prvý, alebo to nechaj na agentovi (create_project).", "Zatím žádné projekty. Vytvoř první, nebo to nech na agentovi (create_project)."),
    ("dash.active", "Being worked on", "Práve sa robí", "Právě se dělá"),
    ("dash.recent", "Recent activity", "Posledná aktivita", "Poslední aktivita"),
    ("feed.empty", "Nothing happened yet.", "Nič sa ešte nestalo.", "Ještě se nic nestalo."),
    // board
    ("board.memory", "🧠 Memory & decisions", "🧠 Pamäť a rozhodnutia", "🧠 Paměť a rozhodnutí"),
    ("board.activity", "📜 Activity", "📜 Aktivita", "📜 Aktivita"),
    ("board.project", "⚙ Project", "⚙ Projekt", "⚙ Projekt"),
    ("board.repo_url", "Repo URL", "Repo URL", "Repo URL"),
    ("board.archived", "Archived", "Archivovaný", "Archivovaný"),
    ("board.new_task", "+ New task", "+ Nový task", "+ Nový úkol"),
    ("board.title_ph", "What needs to be done", "Čo treba spraviť", "Co je potřeba udělat"),
    ("board.desc_ph", "Description, context, links… (markdown)", "Popis, kontext, odkazy… (markdown)", "Popis, kontext, odkazy… (markdown)"),
    ("board.criteria_ph", "Acceptance criteria — one per line", "Akceptačné kritériá — jedno na riadok", "Akceptační kritéria — jedno na řádek"),
    ("board.depends_on", "Depends on", "Závisí od", "Závisí na"),
    ("board.needs_review", "Review when finished", "Po dokončení review", "Po dokončení review"),
    ("board.auto", "⚡ Autonomous worker may take it", "⚡ Smie zobrať autonómny worker", "⚡ Smí převzít autonomní worker"),
    ("board.create_task", "Create task", "Vytvoriť task", "Vytvořit úkol"),
    ("board.project_desc", "Project description", "Popis projektu", "Popis projektu"),
    ("board.last_handoff", "Last handoff", "Posledné odovzdanie", "Poslední předání"),
    ("board.next", "Next:", "Ďalej:", "Dále:"),
    ("board.show_all", "show all {n}", "zobraziť všetkých {n}", "zobrazit všech {n}"),
    ("board.cancelled_hidden", "{n} cancelled tasks are hidden.", "{n} zrušených taskov nie je zobrazených.", "{n} zrušených úkolů není zobrazeno."),
    ("board.sort_prio", "⇅ Sort by priority", "⇅ Zoradiť podľa priority", "⇅ Seřadit podle priority"),
    ("board.sort_confirm", "Reorder the To do column by priority?", "Zoradiť stĺpec Na spracovanie podľa priority?", "Seřadit sloupec K řešení podle priority?"),
    ("board.drag_hint", "Drag cards to reorder — agents take tasks from the top of To do.", "Poradie zmeníš ťahaním kariet — agenti berú tasky zhora stĺpca Na spracovanie.", "Pořadí změníš přetažením karet — agenti berou úkoly shora sloupce K řešení."),
    ("card.criteria", "Criteria", "Kritériá", "Kritéria"),
    ("card.attachments", "Attachments", "Prílohy", "Přílohy"),
    ("card.questions", "Open questions", "Otvorené otázky", "Otevřené otázky"),
    ("card.deps", "Waiting on dependencies", "Čaká na závislosti", "Čeká na závislosti"),
    ("card.auto", "May be taken by the autonomous worker", "Môže zobrať autonómny worker", "Může převzít autonomní worker"),
    // task
    ("task.review", "👁 Review", "👁 Review", "👁 Review"),
    ("task.review_hint", "Check the screenshots in the timeline below. Approve, or send back with a comment — you can attach an image marking the problem.", "Pozri screenshoty v timeline nižšie. Schváľ alebo vráť s komentárom — môžeš priložiť obrázok s vyznačeným problémom.", "Podívej se na screenshoty v timeline níže. Schval nebo vrať s komentářem — můžeš přiložit obrázek s vyznačeným problémem."),
    ("task.review_comment_ph", "Comment (required when sending back)…", "Komentár (pri vrátení povinný)…", "Komentář (při vrácení povinný)…"),
    ("task.approve", "✅ Approve → Done", "✅ Schváliť → Hotové", "✅ Schválit → Hotovo"),
    ("task.request_changes", "↩ Send back for rework", "↩ Vrátiť na prepracovanie", "↩ Vrátit k přepracování"),
    ("task.question_from", "❓ Question from", "❓ Otázka od", "❓ Otázka od"),
    ("task.no_description", "No description.", "Bez popisu.", "Bez popisu."),
    ("task.criteria", "Acceptance criteria", "Akceptačné kritériá", "Akceptační kritéria"),
    ("task.delete_criterion", "Delete criterion?", "Zmazať kritérium?", "Smazat kritérium?"),
    ("task.add_criterion_ph", "Add criterion…", "Pridať kritérium…", "Přidat kritérium…"),
    ("task.timeline", "Timeline", "Timeline", "Timeline"),
    ("task.comment_ph", "Comment for the agent (markdown)…", "Komentár pre agenta (markdown)…", "Komentář pro agenta (markdown)…"),
    ("task.add_comment", "Add comment", "Pridať komentár", "Přidat komentář"),
    ("task.status", "Status", "Stav", "Stav"),
    ("task.agent", "Agent", "Agent", "Agent"),
    ("task.lease", "lease", "lease", "lease"),
    ("task.review_flag", "Review", "Review", "Review"),
    ("task.branch", "Branch", "Branch", "Branch"),
    ("task.pr", "PR", "PR", "PR"),
    ("task.work_time", "Work time", "Čas práce", "Čas práce"),
    ("task.tokens", "Tokens", "Tokeny", "Tokeny"),
    ("task.created", "Created", "Vytvorený", "Vytvořen"),
    ("task.completed", "Done", "Hotový", "Hotov"),
    ("task.depends_on", "Depends on", "Závisí od", "Závisí na"),
    ("task.blocks", "Blocks", "Blokuje", "Blokuje"),
    ("task.images", "Images and files", "Obrázky a súbory", "Obrázky a soubory"),
    ("task.upload", "Upload", "Nahrať", "Nahrát"),
    ("task.delete_file", "Delete this file from the task?", "Zmazať tento súbor z tasku?", "Smazat tento soubor z úkolu?"),
    ("task.uploading", "Uploading…", "Nahrávam…", "Nahrávám…"),
    ("task.attachments", "Attachments", "Prílohy", "Přílohy"),
    ("task.delete", "🗑 Delete task", "🗑 Zmazať task", "🗑 Smazat úkol"),
    ("task.delete_confirm", "Delete this task for good, including its comments, questions and images?", "Natrvalo zmazať tento task aj s komentármi, otázkami a obrázkami?", "Natrvalo smazat tento úkol včetně komentářů, otázek a obrázků?"),
    ("task.edit", "✎ Edit task", "✎ Upraviť task", "✎ Upravit úkol"),
    ("task.title", "Title", "Názov", "Název"),
    ("task.pr_url", "PR URL", "PR URL", "PR URL"),
    ("task.needs_review", "Requires review", "Vyžaduje review", "Vyžaduje review"),
    ("task.auto", "⚡ Autonomous worker", "⚡ Autonómny worker", "⚡ Autonomní worker"),
    ("task.order", "Order", "Poradie", "Pořadí"),
    ("task.to_top", "⤒ To top", "⤒ Na začiatok", "⤒ Na začátek"),
    ("task.up", "↑", "↑", "↑"),
    ("task.down", "↓", "↓", "↓"),
    ("task.to_bottom", "⤓ To bottom", "⤓ Na koniec", "⤓ Na konec"),
    ("task.files_for_task", "Files for the task", "Podklady k tasku", "Podklady k úkolu"),
    ("task.files_added", "Files added", "Pridané podklady", "Přidány podklady"),
    ("err.changes_need_comment", "When sending a task back, say what to change", "Pri vrátení tasku napíš, čo treba zmeniť", "Při vrácení úkolu napiš, co je potřeba změnit"),
    ("err.wrong_current_password", "Current password does not match", "Aktuálne heslo nesedí", "Aktuální heslo nesedí"),
    // memory
    ("mem.title_project", "🧠 Memory: {name}", "🧠 Pamäť: {name}", "🧠 Paměť: {name}"),
    ("mem.title_global", "🧠 Global memory", "🧠 Globálna pamäť", "🧠 Globální paměť"),
    ("mem.add", "+ Add", "+ Pridať", "+ Přidat"),
    ("mem.scope_project", "this project only", "len tento projekt", "jen tento projekt"),
    ("mem.scope_global", "global", "globálne", "globálně"),
    ("mem.title_ph", "Title — e.g. “We use SQLite, not Postgres”", "Nadpis — napr. „Používame SQLite, nie Postgres“", "Nadpis — např. „Používáme SQLite, ne Postgres“"),
    ("mem.body_ph", "For a decision: Context · Decision · Why · Rejected alternatives (markdown)", "Pri rozhodnutí: Kontext · Rozhodnutie · Prečo · Zamietnuté alternatívy (markdown)", "U rozhodnutí: Kontext · Rozhodnutí · Proč · Zamítnuté alternativy (markdown)"),
    ("mem.tags_ph", "tags, comma separated", "tagy, oddelené čiarkou", "tagy, oddělené čárkou"),
    ("mem.supersedes_ph", "replaces #id", "nahrádza #id", "nahrazuje #id"),
    ("mem.search_ph", "Search…", "Hľadať…", "Hledat…"),
    ("mem.all_kinds", "all kinds", "všetky typy", "všechny typy"),
    ("mem.inactive", "include inactive", "aj neaktívne", "i neaktivní"),
    ("mem.empty", "Nothing here yet. Agents record decisions and conventions here via add_memory.", "Nič tu nie je. Agenti sem zapisujú rozhodnutia a konvencie cez add_memory.", "Nic tu není. Agenti sem zapisují rozhodnutí a konvence přes add_memory."),
    ("mem.edit_title", "Edit #{id}", "Upraviť #{id}", "Upravit #{id}"),
    ("mem.f_title", "Title", "Nadpis", "Nadpis"),
    ("mem.f_body", "Content", "Obsah", "Obsah"),
    ("mem.f_tags", "Tags", "Tagy", "Tagy"),
    ("mem.f_status", "Status", "Stav", "Stav"),
    ("ms.active", "active", "aktívne", "aktivní"),
    ("ms.superseded", "superseded", "nahradené", "nahrazeno"),
    ("ms.archived", "archived", "archivované", "archivováno"),
    // activity
    ("act.title", "📜 Activity", "📜 Aktivita", "📜 Aktivita"),
    ("act.hint", "Audit log — everything you or the agents did (last 300 events).", "Audit log — všetko, čo ty alebo agenti spravili (posledných 300 udalostí).", "Audit log — vše, co jsi ty nebo agenti udělali (posledních 300 událostí)."),
    // settings
    ("set.title", "⚙ Settings", "⚙ Nastavenia", "⚙ Nastavení"),
    ("set.connect", "Connecting an agent (Zed / Claude Code)", "Pripojenie agenta (Zed / Claude Code)", "Připojení agenta (Zed / Claude Code)"),
    ("set.zed_hint", "Add to ~/.config/zed/settings.json on every machine (use the machine name after --agent):", "Do ~/.config/zed/settings.json na každom PC (meno za --agent nech je meno toho PC):", "Do ~/.config/zed/settings.json na každém PC (jméno za --agent ať je jméno toho PC):"),
    ("set.cc_hint", "For Claude Code in a terminal:", "Pre Claude Code v termináli:", "Pro Claude Code v terminálu:"),
    ("set.harnessr_file", "Put a .harnessr file with the project slug (first line) in the root of each repo.", "Do koreňa každého repa daj súbor .harnessr so slugom projektu (prvý riadok).", "Do kořene každého repa dej soubor .harnessr se slugem projektu (první řádek)."),
    ("set.upload_hint", "Agents upload images like this:", "Agent nahráva obrázky takto:", "Agent nahrává obrázky takto:"),
    ("set.notifications", "Notifications", "Notifikácie", "Notifikace"),
    ("set.on", "✅ on", "✅ zapnuté", "✅ zapnuto"),
    ("set.off", "❌ off", "❌ vypnuté", "❌ vypnuto"),
    ("set.notify_hint", "Configured in /etc/harnessr/config.toml, section [notify].", "Nastavuje sa v /etc/harnessr/config.toml v sekcii [notify].", "Nastavuje se v /etc/harnessr/config.toml v sekci [notify]."),
    ("set.tokens", "API tokens", "API tokeny", "API tokeny"),
    ("set.token_hint", "For uploads over HTTPS:", "Na upload cez HTTPS:", "Pro upload přes HTTPS:"),
    ("set.new_token", "New token (shown only now):", "Nový token (zobrazí sa len teraz):", "Nový token (zobrazí se jen teď):"),
    ("set.token_name_ph", "name (e.g. ci)", "názov (napr. ci)", "název (např. ci)"),
    ("set.create_token", "Create token", "Vytvoriť token", "Vytvořit token"),
    ("set.password", "Change password", "Zmena hesla", "Změna hesla"),
    ("set.current_pw", "Current password", "Aktuálne heslo", "Aktuální heslo"),
    ("set.new_pw", "New password (min. 8 characters)", "Nové heslo (min. 8 znakov)", "Nové heslo (min. 8 znaků)"),
    ("set.change", "Change", "Zmeniť", "Změnit"),
    ("set.language", "Language", "Jazyk", "Jazyk"),
    // agent sessions / workspace
    ("sess.title", "Agent sessions", "Agenti", "Agenti"),
    ("sess.start", "▶ Start agent", "▶ Spustiť agenta", "▶ Spustit agenta"),
    ("sess.start_on", "Start Claude Code on a machine", "Spustiť Claude Code na PC", "Spustit Claude Code na PC"),
    ("sess.model", "Model", "Model", "Model"),
    ("ws.continue", "Continue in Zed", "Pokračovať v Zede", "Pokračovat v Zedu"),
    ("ws.continue_title", "Continue on the machine", "Pokračovať priamo na PC", "Pokračovat přímo na PC"),
    ("ws.continue_stop", "First stop the session here, so two agents don't edit the same files and conversation at once.", "Najprv tu ukonči session, aby do tých istých súborov a konverzácie nezapisovali dva agenti naraz.", "Nejdřív tu ukonči session, aby do stejných souborů a konverzace nezapisovali dva agenti najednou."),
    ("ws.continue_folder", "1. Open the folder in Zed", "1. Otvor priečinok v Zede", "1. Otevři složku v Zedu"),
    ("ws.continue_zed", "2. In the Agent panel open the thread history — this conversation is listed there for the folder.", "2. V paneli agenta otvor históriu vlákien — táto konverzácia je tam pri tomto priečinku.", "2. V panelu agenta otevři historii vláken — tato konverzace je tam u této složky."),
    ("ws.continue_resume", "Or in a terminal (Claude Code)", "Alebo v termináli (Claude Code)", "Nebo v terminálu (Claude Code)"),
    ("ws.continue_remote", "Paths are on the machine where the session ran. From another PC open it in Zed over SSH (Open Remote Project).", "Cesty sú na PC, kde session bežala. Z iného PC ho otvor v Zede cez SSH (Open Remote Project).", "Cesty jsou na PC, kde session běžela. Z jiného PC ji otevři v Zedu přes SSH (Open Remote Project)."),
    ("ws.copy", "Copy", "Kopírovať", "Kopírovat"),
    ("ws.copied", "Copied ✓", "Skopírované ✓", "Zkopírováno ✓"),
    ("sess.model_default", "Machine default", "Predvolený na PC", "Výchozí na PC"),
    ("sess.worker", "Machine", "Počítač", "Počítač"),
    ("sess.mode", "Permissions", "Povolenia", "Oprávnění"),
    ("sess.worktree", "Separate git worktree on branch task/…", "Samostatný git worktree na vetve task/…", "Samostatný git worktree na větvi task/…"),
    ("sess.prompt", "First instruction", "Prvá inštrukcia", "První instrukce"),
    ("sess.no_workers", "No online machine has this project — run `harnessr init` in its folder on a PC with the worker.", "Žiadny online počítač nemá tento projekt — spusti `harnessr init` v jeho priečinku na PC s workerom.", "Žádný online počítač nemá tento projekt — spusť `harnessr init` v jeho složce na PC s workerem."),
    ("sess.files", "📁 Files", "📁 Súbory", "📁 Soubory"),
    ("sess.none", "No sessions yet.", "Zatiaľ žiadne sessions.", "Zatím žádné sessions."),
    ("sess.moved", "moved on to", "prešiel na", "přešel na"),
    ("ws.now_on", "now working on", "teraz pracuje na", "teď pracuje na"),
    ("sess.auto", "autonomous", "autonómne", "autonomní"),
    ("dash.workers", "Machines", "Počítače", "Počítače"),
    ("dash.sessions", "Running agents", "Bežiaci agenti", "Běžící agenti"),
    ("dash.no_workers", "No machine connected yet. On a PC install the worker (deploy/install-worker.sh) and run `harnessr init` in a project folder.", "Zatiaľ nie je pripojený žiadny počítač. Na PC nainštaluj workera (deploy/install-worker.sh) a v priečinku projektu spusti `harnessr init`.", "Zatím není připojen žádný počítač. Na PC nainštaluj workera (deploy/install-worker.sh) a ve složce projektu spusť `harnessr init`."),
    ("w.online", "online", "online", "online"),
    ("w.offline", "offline", "offline", "offline"),
    ("mode.default", "Ask before actions", "Pýtať sa pred akciami", "Ptát se před akcemi"),
    ("mode.acceptEdits", "Auto-accept edits", "Automaticky prijímať úpravy", "Automaticky přijímat úpravy"),
    ("mode.plan", "Plan only", "Len plánovať", "Jen plánovat"),
    ("mode.dontAsk", "Deny unapproved", "Zamietnuť neschválené", "Zamítnout neschválené"),
    ("mode.bypassPermissions", "No questions (risky)", "Bez pýtania (riskantné)", "Bez ptaní (riskantní)"),
    ("ws.send", "Send", "Odoslať", "Odeslat"),
    ("ws.to_bottom", "Jump to the latest message", "Skok na poslednú správu", "Skok na poslední zprávu"),
    ("ws.restart", "▶ Start new session", "▶ Spustiť novú session", "▶ Spustit novou session"),
    ("ws.restart_ph", "Session ended. Message for a new session on the same machine (empty = default prompt)…", "Session skončila. Správa pre novú session na tom istom stroji (prázdne = predvolený prompt)…", "Session skončila. Zpráva pro novou session na stejném stroji (prázdné = výchozí prompt)…"),
    ("ws.send_note", "Send without interrupting", "Poslať bez prerušenia", "Poslat bez přerušení"),
    ("ws.send_note_hint", "While the agent works it gets the message at its next step and carries on", "Kým agent pracuje, dostane správu pri ďalšom kroku a pokračuje", "Zatímco agent pracuje, dostane zprávu při dalším kroku a pokračuje"),
    ("ws.interrupt_send", "⏹ Interrupt and send", "⏹ Prerušiť a poslať", "⏹ Přerušit a poslat"),
    ("ws.interrupt_hint", "Stops the agent's current step, then sends the message", "Zastaví aktuálny krok agenta a potom pošle správu", "Zastaví aktuální krok agenta a pak pošle zprávu"),
    ("ws.inbox_waiting", "waiting for the agent's next step", "čaká na ďalší krok agenta", "čeká na další krok agenta"),
    ("ws.inbox_hook", "delivered while working", "doručené počas práce", "doručeno během práce"),
    ("ws.inbox_prompt", "delivered", "doručené", "doručeno"),
    ("auto.title", "Autopilot", "Autopilot", "Autopilot"),
    ("auto.on", "on", "zapnutý", "zapnutý"),
    ("auto.off", "off", "vypnutý", "vypnutý"),
    ("auto.turn_on", "Turn on", "Zapnúť", "Zapnout"),
    ("auto.turn_off", "Turn off", "Vypnúť", "Vypnout"),
    ("auto.max", "Agents at once", "Agentov naraz", "Agentů najednou"),
    ("auto.hint", "Agents take To do tasks on their own, top first, on online machines with this project. They run without permission prompts, each on its task's branch in its own worktree; finished work waits for your review. Running agents finish their task when you turn it off.", "Agenti si sami berú tasky z Na spracovanie, zhora, na online počítačoch s týmto projektom. Bežia bez pýtania povolení, každý na vetve svojho tasku vo vlastnom worktree; hotová práca čaká na tvoje review. Po vypnutí bežiaci agenti svoj task dokončia.", "Agenti si sami berou úkoly z K vyřízení, shora, na online počítačích s tímto projektem. Běží bez ptaní na povolení, každý na větvi svého úkolu ve vlastním worktree; hotová práce čeká na tvé review. Po vypnutí běžící agenti svůj úkol dokončí."),
    ("auto.on_event", "🤖 Autopilot on", "🤖 Autopilot zapnutý", "🤖 Autopilot zapnut"),
    ("auto.off_event", "🤖 Autopilot off", "🤖 Autopilot vypnutý", "🤖 Autopilot vypnut"),
    ("sess.dispatcher", "🧭 Dispatcher", "🧭 Dispečer", "🧭 Dispečer"),
    ("sess.dispatcher_hint", "Does not work on tasks itself: starts agents on tasks, steers them and is told about project events. Talk to it in its chat.", "Sám na taskoch nerobí: spúšťa na ne agentov, usmerňuje ich a dostáva udalosti projektu. Bavíš sa s ním v jeho chate.", "Sám na úkolech nepracuje: spouští na ně agenty, usměrňuje je a dostává události projektu. Bavíš se s ním v jeho chatu."),
    ("ws.cancel", "Interrupt", "Prerušiť", "Přerušit"),
    ("ws.stop", "End session", "Ukončiť session", "Ukončit session"),
    ("ws.stop_confirm", "End this agent session? The agent process will be stopped.", "Ukončiť túto session? Proces agenta sa zastaví.", "Ukončit tuto session? Proces agenta se zastaví."),
    ("ws.prompt_ph", "Message for Claude… (Ctrl+Enter to send)", "Správa pre Claude… (Ctrl+Enter odošle)", "Zpráva pro Claude… (Ctrl+Enter odešle)"),
    ("ws.files", "Files", "Súbory", "Soubory"),
    ("ws.changes", "Changes", "Zmeny", "Změny"),
    ("ws.history", "History", "História", "Historie"),
    ("ws.filter_ph", "Find file…", "Hľadať súbor…", "Hledat soubor…"),
    ("ws.no_changes", "No uncommitted changes.", "Žiadne necommitnuté zmeny.", "Žádné necommitnuté změny."),
    ("ws.commit", "Commit", "Commit", "Commit"),
    ("ws.commit_ph", "Commit message", "Správa commitu", "Zpráva commitu"),
    ("ws.push", "Push", "Push", "Push"),
    ("ws.pull", "Pull", "Pull", "Pull"),
    ("ws.fetch", "Fetch", "Fetch", "Fetch"),
    ("ws.unmerged", "Branch {b} has {n} commit(s) not in {base}.", "Vetva {b} má {n} commit(ov), ktoré nie sú v {base}.", "Větev {b} má {n} commit(ů), které nejsou v {base}."),
    ("ws.in_sync", "Everything from {b} is already in {base}.", "Všetko z {b} už je v {base}.", "Vše z {b} už je v {base}."),
    ("ws.merge", "Merge into {base}", "Zlúčiť do {base}", "Sloučit do {base}"),
    ("ws.merge_push", "and push {base}", "a pushnúť {base}", "a pushnout {base}"),
    ("ws.merge_confirm", "Merge {b} into {base} in the main checkout on this PC?", "Zlúčiť {b} do {base} v hlavnom checkoute na tomto PC?", "Sloučit {b} do {base} v hlavním checkoutu na tomto PC?"),
    ("ws.merged", "Merged ✓", "Zlúčené ✓", "Sloučeno ✓"),
    ("ws.refresh", "Refresh", "Obnoviť", "Obnovit"),
    ("ws.attach", "📎 Attach to task", "📎 Priložiť k tasku", "📎 Přiložit k úkolu"),
    ("ws.attached", "Attached to the task ✓", "Priložené k tasku ✓", "Přiloženo k úkolu ✓"),
    ("ws.binary", "Binary file", "Binárny súbor", "Binární soubor"),
    ("ws.download", "Download", "Stiahnuť", "Stáhnout"),
    ("ws.rendered", "Rendered", "Náhľad", "Náhled"),
    ("ws.source", "Source", "Zdroj", "Zdroj"),
    ("ws.thinking", "Thinking", "Premýšľanie", "Přemýšlení"),
    ("ws.plan", "Plan", "Plán", "Plán"),
    ("ws.permission", "Permission needed", "Potrebné povolenie", "Potřebné oprávnění"),
    ("ws.question", "Claude asks", "Claude sa pýta", "Claude se ptá"),
    ("ws.answer", "Answer", "Odpovedať", "Odpovědět"),
    ("ws.skip", "Skip", "Preskočiť", "Přeskočit"),
    ("ws.other_ph", "Your own answer or a note (optional)…", "Vlastná odpoveď alebo poznámka (nepovinné)…", "Vlastní odpověď nebo poznámka (nepovinné)…"),
    ("ws.answered", "Answered", "Zodpovedané", "Zodpovězeno"),
    ("ws.skipped", "Skipped", "Preskočené", "Přeskočeno"),
    ("ws.open_link", "Open", "Otvoriť", "Otevřít"),
    ("ws.done", "Done", "Hotovo", "Hotovo"),
    ("ws.status.starting", "starting", "štartuje", "startuje"),
    ("ws.status.idle", "waiting", "čaká", "čeká"),
    ("ws.status.running", "working", "pracuje", "pracuje"),
    ("ws.status.ended", "ended", "ukončená", "ukončena"),
    ("ws.status.error", "error", "chyba", "chyba"),
    ("ws.turn_end", "turn finished", "agent dokončil krok", "agent dokončil krok"),
    ("ws.offline", "The machine is offline — files and the agent are unavailable.", "Počítač je offline — súbory ani agent nie sú dostupné.", "Počítač je offline — soubory ani agent nejsou dostupné."),
    ("ws.select_file", "Select a file on the left.", "Vyber súbor vľavo.", "Vyber soubor vlevo."),
    ("ws.too_large", "Too large to show.", "Príliš veľký na zobrazenie.", "Příliš velký k zobrazení."),
    ("ws.truncated", "(truncated)", "(skrátené)", "(zkráceno)"),
    ("ws.whole_diff", "Whole diff", "Celý diff", "Celý diff"),
    ("ws.you", "you", "ty", "ty"),
    ("ws.agent", "Claude", "Claude", "Claude"),
    ("ws.copy_path", "Copy path", "Kopírovať cestu", "Kopírovat cestu"),
    ("ws.root_repo", "main checkout", "hlavné repo", "hlavní repo"),
];

fn table() -> &'static HashMap<&'static str, [&'static str; 3]> {
    static T: OnceLock<HashMap<&'static str, [&'static str; 3]>> = OnceLock::new();
    T.get_or_init(|| TABLE.iter().map(|(k, en, sk, cs)| (*k, [*en, *sk, *cs])).collect())
}

/// Translates `key` into `lang`; unknown keys are returned as-is.
pub fn tr(lang: &str, key: &str) -> String {
    match table().get(key) {
        Some(v) => match lang {
            "sk" => v[1],
            "cs" => v[2],
            _ => v[0],
        }
        .to_string(),
        None => key.to_string(),
    }
}

/// Translation in the current request's language.
pub fn t(key: &str) -> String {
    tr(current(), key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every t("…") used in a template must exist in the table.
    #[test]
    fn templates_use_known_keys() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/templates");
        let mut missing = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            for part in text.split("t(\"").skip(1) {
                let key = part.split('"').next().unwrap();
                if !key.ends_with('.') && !table().contains_key(key) {
                    missing.push(format!("{}: {key}", path.file_name().unwrap().to_string_lossy()));
                }
            }
        }
        assert!(missing.is_empty(), "missing translations: {missing:?}");
    }

    #[test]
    fn no_duplicate_keys() {
        assert_eq!(table().len(), TABLE.len());
    }
}
