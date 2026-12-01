# CLAUDE.md : fork de Kanzo

Ce dépôt est un **fork complet** de [emanuele-em/kanzo](https://github.com/emanuele-em/kanzo)
(AGPL-3.0), un kanban auto-hébergé pour humains et agents de code : un seul binaire Rust
qui sert le board web et un serveur MCP. Le fork ajoute quatre fonctionnalités que l'amont
n'a pas : voir [`docs/fork/ROADMAP.md`](docs/fork/ROADMAP.md), qui est la source de vérité
du travail à faire.

Base du fork : `upstream/main` @ `27d698c` (2026-11-30, v0.4.3 + #96/#97), fusionné dans `main`.

## Remotes

- `upstream` → https://github.com/emanuele-em/kanzo (lecture seule, pour récupérer les correctifs)
- `origin` → https://github.com/gidehault/fuda, un vrai fork GitHub de Kanzo. Ne pas pousser ailleurs.
  Une PR ouverte depuis ce fork vise par défaut le dépôt parent : toujours passer
  `--repo gidehault/fuda --base main` (ou l'équivalent), jamais `emanuele-em/kanzo`.
- `gidehault/fuda-archive` : l'ancien dépôt, d'avant le fork GitHub. Il garde les PR #2 à #6 des phases 0 à 4.

## Avant de commencer

1. Lis `docs/fork/ROADMAP.md` en entier, puis `.github/CONTRIBUTING.md` (carte des fichiers,
   principes de légèreté). Ces principes s'appliquent toujours au fork.
2. Les **décisions ouvertes** listées dans la roadmap (nom du fork, colonnes globales ou par
   projet, etc.) se posent à l'utilisateur **avant** d'implémenter la phase concernée. Ne les
   tranche pas seul.
3. Travaille phase par phase, dans l'ordre de la roadmap. Une branche par phase
   (`fork/<phase>`), une pull request par phase. La tâche est finie quand la PR est ouverte.

## Commandes

```sh
cargo run -- --home /tmp/k --port 4300   # board jetable pour tester
cargo test --locked
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```

Les trois dernières doivent passer avant chaque commit (c'est ce que lance la CI).
Pour tout changement de l'UI : tester dans un navigateur, en clair et en sombre.

## Règles du projet (héritées de l'amont)

- **Léger.** Aucune nouvelle dépendance sans raison forte ; la justifier dans le commit.
- **Peu de tokens.** Les réponses MCP restent du texte court. Toute nouvelle sortie MCP
  doit être aussi concise que l'existante.
- **Web simple.** `src/index.html` + `src/app.js` : HTML/CSS/JS sans étape de build,
  compatibles Safari 13.1, Chrome 80, Firefox 78 (pas de `?.=`, pas de `structuredClone`,
  pas de top-level await, etc.).
- **Une connexion SQLite courte par opération.** Ne pas garder de connexion ouverte.
- **Migrations append-only** : on ajoute une entrée à la fin de `FORK_MIGRATIONS` dans
  `src/fork.rs` (jamais dans `MIGRATIONS` de `src/store.rs`, réservé à l'amont), on ne
  modifie jamais une migration existante. Tables du fork préfixées `fuda_`. Toute nouvelle table doit
  avoir ses triggers `UPDATE meta SET value = value + 1 WHERE key = 'changes'` comme les autres.
- **Petits commits** : un changement par commit, sujet court à l'impératif, corps qui dit pourquoi.

## Règles propres au fork

- **Rester rebasable.** Minimiser les diffs dans le code existant : préférer de nouveaux
  modules (`src/webhooks.rs`, `src/attachments.rs`…) et des points d'accroche courts dans
  les fichiers amont. Ne pas reformater ni renommer du code amont sans nécessité.
- **Compatibilité des données.** Un `kanzo.db` créé par Kanzo amont doit s'ouvrir dans le
  fork sans perte. Le sens inverse n'est pas garanti : le documenter dans le CHANGELOG.
- **Licence AGPL-3.0.** Garder `LICENSE` et les mentions de copyright. Le fork reste AGPL.
  Le README doit indiquer clairement qu'il s'agit d'une version modifiée de Kanzo (phase 0).
- **Tests.** Chaque fonctionnalité arrive avec ses tests Rust (modules `#[cfg(test)]` existants
  de `store.rs`, `mcp.rs`, `web.rs` comme modèles).
- **Sync et partage.** Toute donnée nouvelle (fichiers, réglages) doit être pensée pour
  `kanzo sync` (`src/sync.rs`) et `kanzo share/join` (`src/share.rs`) : soit elle suit le
  board, soit elle reste volontairement locale (comme `push.json`, `config.toml`). Le dire.

## Récupérer l'amont

```sh
git fetch upstream
git rebase upstream/main      # ou merge, au choix de l'utilisateur
```

En cas de conflit sur les colonnes ou les images, la roadmap dit quelle version garder.
