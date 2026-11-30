# Roadmap du fork

Quatre fonctionnalités, plus une phase 0 de mise en place. Ordre conseillé : 0 → 1 → 2 → 3 → 4.
Les phases 1 (webhooks) et 2 (images MCP) sont les plus contenues et bâtissent sur de
l'existant. La phase 4 (colonnes) est la plus structurante et touche le plus de code.

Pour chaque phase : **décisions ouvertes** (à poser à l'utilisateur avant de coder),
**état actuel** (avec pointeurs dans le code au commit `d0b7dd5`), **conception proposée**,
**critères d'acceptation**.

---

## Phase 0 : mise en place du fork

**Décisions ouvertes**
- Nom du fork (binaire, crate, titre de l'UI). Le garder « kanzo » est possible pour un usage
  perso. Pour le diffuser, un autre nom évite la confusion avec le projet d'origine.
- Dépôt `origin` (URL GitHub de l'utilisateur).

**À faire**
- Ajouter en tête de `README.md` un encart : version modifiée de Kanzo
  (lien vers l'amont), sous AGPL-3.0, liste courte des ajouts.
- Si renommage : `Cargo.toml` (`name`, `repository`), `server.json`, `dist-workspace.toml`,
  textes de `src/index.html` / `src/app.js` / `src/zh-cn.js`, `SUBJECT` dans `src/push.rs`,
  URLs de l'updater dans `src/update.rs`.
- **Désactiver ou rediriger l'auto-update** (`src/update.rs`, commande `kanzo update` et
  bouton « Check for updates ») : sinon le binaire du fork se remplace par la release amont.
- Adapter `.github/workflows/` : garder la CI (fmt, clippy, test), désactiver ce qui
  publie (releases signées, registry MCP) tant que l'utilisateur ne l'a pas demandé.
- Entrée `## Fork` dans `CHANGELOG.md`.

**Acceptation** : `cargo test` passe, `kanzo update` ne peut plus installer une release amont,
le README dit que c'est un fork.

**Fait** (branche `fork/setup`, PR #2) : nom « Fuda », binaire `fuda`, port 4243, dossier
`~/fuda` (`FUDA_HOME`), fichier de données toujours `kanzo.db`. Auto-update désactivé
(`fuda update` renvoie vers une recompilation). CI conservée ; workflows de publication
passés en `workflow_dispatch`. Encart fork dans le README, section `## Fork` du CHANGELOG.

---

## Phase 1 : webhooks sur événements

**Fait** (branche `fork/webhooks`, PR #3). Décisions : tous les événements, filtrables par
type, projet et colonne d'arrivée ; liste dans `kanzo.db` (table `fuda_webhooks`, donc
synchronisée, secret compris) ; **une seule machine émettrice par board**
(`meta.webhooks_sender`, nom d'hôte, modifiable dans Settings), car un curseur local seul
n'empêchait pas deux machines synchronisées d'envoyer chacune. Curseur local
`webhooks.json`, hors sync. Charge utile = état courant de la tâche au moment de l'envoi.
Événements purgés (`events_kept`) avant envoi : perdus, signalés dans le journal.

**Décisions ouvertes**
- Événements à exposer (proposition : tous ceux de la table `events`, filtrables par webhook).
- Où configurer : réglages du board (stockés dans `kanzo.db`, donc synchronisés) ou
  `config.toml` (local à la machine) ? Proposition : `kanzo.db` pour la liste, mais
  **l'envoi n'a lieu que sur une machine** (voir plus bas).

**État actuel**
- Table `events` (migration dans `src/store.rs`, ~l.60) remplie par des **triggers SQLite**
  dans la même transaction que le changement : `task.created`, `task.moved`
  (`status_from` → `status_to`), `task.updated`, `task.deleted`, `comment.added`.
  Chaque ligne : `id`, `at`, `kind`, `task_id`, `project_id`, `project` (slug),
  `status_from`, `status_to`, `author`, `nonce`.
- `GET /api/events?since=<id>&wait=25` en long-polling (`src/web.rs`, fn `events`, ~l.563,
  et `read_events`). Le serveur relit le board seulement quand le compteur de `kanzo.db`
  change (`home.db_stamp()`).
- `src/push.rs` montre le modèle à suivre : une tâche de fond qui surveille le compteur
  toutes les 2 s et fait des requêtes sortantes **avec curl** (pas de client HTTP en dépendance).

**Conception proposée**
- Nouvelle table (migration append-only) :
  `webhooks(id, url, secret, kinds TEXT /* "task.moved,comment.added" ou "" = tous */,
  project_id NULL, status_to NULL /* ex. ne déclencher que vers "review" */, enabled, created_at)`
  + triggers `changes`.
- Curseur d'envoi **local à la machine** (fichier `webhooks.json` dans le dossier de données,
  exclu de `kanzo sync` comme `push.json`) : dernier `events.id` + `nonce` envoyé. Sinon deux
  machines synchronisées enverraient chaque événement deux fois. Une machine qui a fait
  `kanzo join` n'envoie rien : c'est le board hôte qui envoie.
- Nouveau module `src/webhooks.rs` : boucle de fond (démarrée avec le serveur, arrêtée par le
  `CancellationToken` existant) qui lit les nouveaux événements, les filtre et fait un
  `POST` JSON par webhook via curl :
  `{ "id", "at", "kind", "task": { "id", "key": "api#12", "title", "status" }, "project",
  "status_from", "status_to", "author" }`.
  En-têtes : `Content-Type: application/json`, `X-Kanzo-Event: <kind>`,
  `X-Kanzo-Signature: sha256=<HMAC(secret, body)>` (`sha2` est déjà dans l'arbre de
  dépendances via rmcp ; vérifier avant d'ajouter `hmac`, sinon HMAC à la main sur `sha2`).
- Retries : 3 tentatives avec backoff (1 s, 10 s, 60 s), puis on avance le curseur et on
  journalise l'échec. Timeout curl 5 s. Ne jamais bloquer le serveur.
- API : `GET/POST /api/webhooks`, `PATCH/DELETE /api/webhooks/{id}`,
  `POST /api/webhooks/{id}/test`. Refuser aux invités (`no_guests`, comme `/api/push`).
- UI : section « Webhooks » dans le menu Settings (`src/app.js`) : liste, ajout
  (URL, événements, projet, colonne cible), test, activer/désactiver.
- Pas d'outil MCP pour gérer les webhooks : c'est de la config humaine. Ça économise
  les tokens.

**Acceptation**
- Déplacer une tâche de `todo` à `doing` envoie un POST `task.moved` signé à l'URL
  configurée, en moins de 3 s.
- Filtre `status_to=review` : seuls les passages vers `review` déclenchent l'envoi.
- Deux machines synchronisées : un seul envoi.
- Tests : filtrage, signature, curseur (pas de double envoi après redémarrage). La partie
  réseau doit être injectable pour les tests (pas de vrai curl dans `cargo test`).

---

## Phase 2 : images complètes via MCP et dans les commentaires

**Fait** (branche `fork/images`, PR #4). Décisions : 25 Mo max, la même constante que le web
(`images::LIMIT`) ; `get_task` n'envoie les images en contenu MCP qu'avec `with_images: true`
(5 au plus, les autres nommées pour `get_image`), sa sortie texte reste identique. Sauvegarde
commune web + MCP dans `src/images.rs`, qui vérifie aussi la signature des fichiers (web
compris). `images: [{data, mime} | {path}]` sur `add_comment` (images du commentaire),
`create_task` et `update_task` (images de la tâche elle-même, `comment_id` nul, comme un
collage dans le panneau). `path` refusé en HTTP ; sur un board rejoint, le `kanzo mcp` local
lit le fichier et l'envoie à l'hôte en base64, et rapporte les images que l'hôte renvoie.
Nouvel outil `get_image` (onze outils, liste ~4,4 Ko au lieu de ~3,9). Sync et partage : rien
de neuf, les images restent des fichiers de `images/` que `sync` et `share` gèrent déjà.

**Décisions ouvertes**
- Taille maximale d'une image envoyée par un agent (proposition : la même que le web,
  `IMAGE_LIMIT` = 25 Mo, `src/web.rs` l.26).
- Par défaut, `get_task` renvoie-t-il les images en contenu MCP, ou seulement à la demande ?
  Proposition : à la demande (`with_images: true`), pour ne pas exploser les tokens.

**État actuel**
- Le web gère déjà les images dans les commentaires : table `images(task_id, comment_id, file)`
  (migration `src/store.rs` ~l.36), fichiers nommés `<hash16>.<ext>` dans `home.images()`,
  `POST /api/images` (fn `save_image`, `src/web.rs` ~l.946) puis `add_comment(..., images)`.
  Types : `IMAGE_TYPES` (`src/store.rs` ~l.1429) png/jpg/gif/webp.
- MCP (`src/mcp.rs`) :
  - `add_comment` (~l.580) appelle `store.add_comment(task.id, &author, &args.body, &[])`.
    **Un agent ne peut joindre aucune image.**
  - `get_task` (~l.500) et le formatage (~l.725-775) renvoient seulement des **chemins
    locaux** (`Images: /chemin/abc.png`). Ça marche pour un agent sur la même machine,
    mais **pas pour un agent distant** sur un board partagé (`/mcp` en HTTP).
  - `share.rs` (`fetch_images`, en-tête `x-kanzo-images`) recopie les images d'un board
    rejoint vers la machine locale. À garder en tête pour la cohérence.

**Conception proposée**
- Factoriser la sauvegarde d'image (hash + écriture + validation de type) de `save_image`
  dans une fonction de `home.rs` ou `store.rs`, utilisée par le web **et** le MCP.
- `add_comment` et `create_task` / `update_task` MCP : nouveau paramètre optionnel
  `images: [{ data: base64, mime: "image/png" } | { path: "/chemin/local.png" }]`.
  `path` seulement en stdio (agent local) ; en HTTP, refuser `path`.
- `get_task` : paramètre `with_images: bool`. Si vrai, ajouter au `CallToolResult` des blocs
  `Content::image(base64, mime)` (rmcp les supporte) après le texte, avec un plafond
  (proposition : 5 images, sinon dire combien ont été omises).
- Nouvel outil léger `get_image { file }` pour récupérer une image précise par son nom.
- Description des outils : une ligne chacun, pas plus (tokens).

**Acceptation**
- Un agent en HTTP (board partagé) peut joindre une capture d'écran à un commentaire et
  la voir apparaître dans le board.
- Un agent peut demander les images d'une tâche et les recevoir comme images MCP.
- Sortie texte de `get_task` sans `with_images` : identique à l'amont (mesurer les tokens).

---

## Phase 3 : pièces jointes (PDF et autres fichiers)

**Fait** (branche `fork/attachments`, PR #5). Décisions : liste blanche pdf, txt, md, csv,
json, log, zip, docx, xlsx, l'extension du nom devant correspondre au contenu (signature
`%PDF-` ou `PK`, UTF-8 sans NUL pour le texte) ; 25 Mo max par fichier ; `fuda sync` ne
transporte que les fichiers de 5 Mo au plus, les autres restent sur la machine qui les a
reçus (colonne `computer`) et l'UI le dit. Table séparée `fuda_attachments` plutôt que des
colonnes sur `images` : la table amont reste intacte, les images gardent leur circuit, et
Kanzo amont ignore simplement la nouvelle table. Fichiers dans `files/`, nommés
`<hash16>.<ext>`. Téléchargement par id (`GET /files/{id}`), car un même contenu peut être
joint sous deux noms : toujours en `Content-Disposition: attachment`, avec
`Content-Security-Policy: sandbox` et `nosniff`. MCP : `files: [{path} | {data, name}]` sur
`add_comment`, `create_task` et `update_task`, ligne `Files:` dans `get_task` (sortie
inchangée sans pièce jointe), nouvel outil `get_attachment { id }` qui renvoie une ressource
MCP (douze outils). Partage : un board rejoint relaie les ressources de l'hôte et envoie les
`path` en base64. Limites connues : un fichier envoyé mais jamais rattaché reste sur disque
(comme les images amont) ; en stdio, `get_attachment` échoue au-delà d'environ 12 Mo (limite
de 16 Mo par message de rmcp).

**Décisions ouvertes**
- Types autorisés. Proposition : liste blanche (pdf, txt, md, csv, json, log, zip, docx, xlsx)
  plutôt que « tout », pour la sécurité (fichiers servis par le board).
- Taille maximale par fichier (proposition 25 Mo) et **comportement avec `kanzo sync`** :
  les fichiers vont dans le dépôt git de sync. Proposition : synchroniser jusqu'à un seuil
  (ex. 5 Mo), au-delà garder local et l'indiquer dans l'UI. Sinon proposer Git LFS.

**État actuel** : tout est pensé « image » : table `images`, `valid_image_file`
(`src/store.rs` ~l.1436), route `GET /images/{file}` qui sert avec le MIME de l'image
(`image_file`, `src/web.rs` ~l.924), collage dans le champ de commentaire (`app.js` ~l.1679,
gestionnaire `paste`).

**Conception proposée**
- Généraliser plutôt que dupliquer : migration qui ajoute à `images` les colonnes
  `name TEXT` (nom d'origine), `mime TEXT`, `size INTEGER`, et la considérer comme
  table des pièces jointes (l'image n'est qu'un type). Garder le nom de table pour
  limiter le diff avec l'amont, ou créer une vue `attachments`.
- Fichiers dans le même dossier, nommés `<hash16>.<ext>` ; `valid_image_file` devient
  `valid_attachment_file` avec la liste blanche élargie.
- Servir les non-images avec `Content-Disposition: attachment; filename="<name>"` et
  `X-Content-Type-Options: nosniff`. **Jamais** servir de HTML/SVG inline (XSS sur le board).
- UI : bouton trombone + glisser-déposer dans tâche et commentaire, affichage en puce
  (icône, nom, taille, lien de téléchargement), aperçu inline pour les images comme aujourd'hui.
- MCP : les pièces jointes non-images apparaissent dans `get_task` comme
  `Files: rapport.pdf (240 Ko)`. Un outil `get_attachment { file }` renvoie le contenu en
  ressource MCP (`EmbeddedResource` / blob base64). `add_comment` accepte des fichiers
  comme en phase 2.
- `share.rs` : `fetch_images` doit aussi rapatrier les pièces jointes (ou les servir à la demande).

**Acceptation**
- Glisser un PDF dans un commentaire l'attache, il se télécharge avec son nom d'origine.
- Un fichier HTML ou SVG est refusé (ou servi uniquement en téléchargement).
- Un agent peut lister et lire une pièce jointe via MCP.
- Les anciennes images s'affichent toujours, un `kanzo.db` amont s'ouvre sans perte.

---

## Phase 4 : colonnes personnalisées

**Fait** (branche `fork/columns`, PR #6). Décisions : colonnes **globales au board** ; limites
WIP **indicatives** (l'en-tête affiche `total/limite` sur tout le board, en rouge au-delà, rien
n'est bloqué) ; supprimer une colonne non vide **déplace** ses tâches, de tous les projets, en
fin d'une colonne choisie (refus sans cible), et désactive les webhooks dont `status_to` la
visait ; compatibilité amont **documentée** seulement (CHANGELOG : un board avec des tâches dans
une colonne ajoutée ne s'affiche plus correctement dans Kanzo amont). Table `fuda_columns(key,
label, position, color, wip)` qui porte les colonnes ajoutées et les réglages des colonnes de
base ; trigger d'intégrité qui refuse une tâche dans une colonne inconnue.
**Simplification par rapport à la conception ci-dessous : rôles fixes sur les clés de base au
lieu de rôles réassignables.** `todo`, `doing`, `review` et `done` (et `backlog`, toujours
optionnel) gardent leur clé, leur place et leur rôle pour toujours : on peut les renommer, les
colorer et leur mettre un WIP, pas les supprimer ni les déplacer. Les colonnes ajoutées n'ont
aucun rôle, se placent entre `todo` et `done` et sont supprimables. Pourquoi : le code n'a
que peu de rôles en dur (création et `next_task` sur `todo`/`doing`, escalade sur `review`,
dépendances et pagination sur `done`), et les instructions et descriptions d'outils MCP citent
ces clés : des rôles réassignables auraient demandé de toucher tous ces points et de générer
les instructions, pour un besoin (« QA », « Bloqué », renommer « doing ») que les colonnes
ajoutées et les labels couvrent déjà. Ainsi `tasks.status` contient toujours une clé, aucune
tâche n'est réécrite, et les instructions MCP restent identiques ; seule `list_projects` ajoute
une ligne `Columns:` quand des colonnes ont été ajoutées. Clé d'une colonne ajoutée : slug
immuable du label à la création. Limite connue : l'export n'inclut ni labels, ni couleurs, ni
WIP.

**Contexte important.** L'amont a déjà refusé cette fonctionnalité : la PR #3
(`configurable-columns`, Edward Niewold) rendait colonnes et rôles configurables via
`config.toml`. Le mainteneur l'a remplacée par des colonnes fixes avec un backlog optionnel
(commit `d20c23b`). Ses raisons : la config des colonnes doit vivre sur le board (dans
`kanzo.db`) et pas dans un fichier, il y avait des cas limites (une colonne « working »
pouvait aussi être « done »), et un `config.toml` synchronisé empêchait de démarrer.
**Ces trois points sont le cahier des charges.** Le commit d'origine `36fe072`
(« Make the columns' roles configurable ») reste consultable (`git show 36fe072`) comme
inspiration, sur une base plus ancienne (0.1.3).

**Décisions ouvertes**
- Colonnes **globales au board** (plus simple, recommandé) ou **par projet** (bien plus lourd :
  la vue « tous projets » doit fusionner des colonnes différentes) ?
- Limites WIP par colonne : oui ou non ?
- Sort des tâches quand on supprime une colonne : refuser tant qu'elle n'est pas vide
  (comme le backlog aujourd'hui) ou les déplacer vers une colonne choisie ?

**État actuel**
- `const STATUSES: [&str; 4] = ["todo", "doing", "review", "done"]` (`src/store.rs` ~l.318),
  `DONE = STATUSES[3]`, `BACKLOG = "backlog"` activable via `meta.backlog` (`set_backlog`, ~l.362).
  `statuses()` (~l.358) construit la liste à l'ouverture.
- `tasks.status` est un texte libre. `check_status` (~l.953) valide contre `statuses()`.
- **Rôles implicites en dur** (environ 45 références hors tests, `grep -n '"todo"\|"doing"\|"review"\|DONE' src/*.rs src/app.js`) :
  - entrée : `next_task` (MCP) prend dans `todo` ; les agents ignorent le backlog ;
  - en cours : `next_task` déplace vers `doing` ;
  - revue / escalade : la remise à l'humain et `escalated` passent par `review`
    (`src/mcp.rs`, instructions ~l.42 et `update_task`) ; `push.rs` notifie l'escalade ;
  - terminé : dépendances `task_waits` (« bloqué tant que pas done »), pagination des done
    (`list_tasks_keeping_done`), masquage, export.
  - Front : `app.js` lit `state.board.statuses` (l.242, 720-776, 1429) ; couleurs
    `STATUS_COLORS` indexées depuis `todo` (l.244).
- Les instructions MCP envoyées aux agents citent les noms de colonnes en clair.

**Conception proposée**
- Table `columns(id, key TEXT UNIQUE /* identifiant stable stocké dans tasks.status */,
  label TEXT, position REAL, color TEXT NULL, role TEXT NULL, wip INTEGER NULL)`
  + triggers `changes`. Migration qui la remplit avec backlog (si `meta.backlog`), todo,
  doing, review, done, et les rôles `backlog`, `inbox`, `working`, `review`, `done`.
- **Rôles** (chacun porté par au plus une colonne ; `inbox` et `done` obligatoires) :
  `inbox` (où les agents prennent), `working` (où `next_task` déplace), `review`
  (escalade/remise à l'humain ; si absente, l'escalade marque juste `escalated`),
  `done` (terminal : dépendances, pagination, masquage), `backlog` (ignoré des agents).
  Contraintes en base ou dans `store.rs` : une colonne `done` ne peut pas avoir d'autre rôle.
- Remplacer chaque nom en dur par `store.role(Role::Done)` etc. Garder les constantes
  comme valeurs par défaut de la migration seulement.
- `key` est immuable (renommer = changer `label`), pour que `tasks.status`, les événements
  et les webhooks restent stables.
- Instructions MCP : générées à partir des rôles (« prends dans `<inbox>`, remets dans
  `<review>` »), toujours aussi courtes.
- API : `GET/POST /api/columns`, `PATCH/DELETE /api/columns/{key}`,
  `POST /api/columns/{key}/move`. `set_backlog` devient un raccourci (ou est retiré de l'UI).
- UI : édition des colonnes dans Settings (ajout, renommage, couleur, rôle, réordonner
  par glisser) ; en-tête de colonne avec compteur et limite WIP si définie.
- Compatibilité : si un jour on fait un rebase sur un amont qui touche `STATUSES`, garder
  la version du fork et réappliquer la logique amont via les rôles.

**Acceptation**
- Créer une colonne « QA » entre review et done, y glisser une tâche, tout fonctionne
  (board, recherche, export, events, webhooks).
- Renommer « doing » en « En cours » : `next_task` déplace toujours dans la bonne colonne.
- Impossible de supprimer la colonne de rôle `done` ou `inbox`, ou de donner deux rôles
  incompatibles.
- Un `kanzo.db` amont migre vers les 4 ou 5 colonnes équivalentes sans changer aucune tâche.
- Les instructions MCP et `next_task` respectent les rôles (tests dans `mcp.rs`).

---

## Risque transverse : numérotation des migrations

**Tranché en phase 1** : le fork a sa propre piste de migrations, `FORK_MIGRATIONS` dans
`src/fork.rs`, suivie par la clé `meta.fork_version`. `MIGRATIONS` et `schema_version` restent
ceux de l'amont : un rebase n'y crée jamais de conflit de rang, et un Kanzo amont ouvre
toujours la base. Les tables du fork sont préfixées `fuda_`.

## Hors périmètre (pour l'instant)

- Colonnes par projet (sauf décision contraire en phase 4).
- Authentification sur le board partagé (aujourd'hui sans login : réseau de confiance seulement).
- Publication de releases du fork.
