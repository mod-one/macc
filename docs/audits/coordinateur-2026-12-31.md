# Audit du coordinateur MACC · 31 décembre 2026

Révision examinée `2822479146e2301bf2e20b3973aa87676ffefc76` sur `client/new_tui`. Les douze reproductions de [l’audit précédent](coordinateur-2026-12-30.md) ne déclenchent plus les défauts décrits. Les variantes ci-dessous montrent encore des publications injustifiées. Je déconseille d’activer l’intégration automatique sans surveillance sur une branche de livraison.

## Synthèse

| Priorité | Risque | Action |
|---|---|---|
| P1 · 1 et 2 | B peut être publiée avec un verdict rejeté ou sans le code de A | Recalculer les preuves depuis la révision exacte de référence |
| P1 · 3 à 5 | Un simple exemple, des balises contradictoires ou un chemin interdit suffisent à créditer une tâche | Vérifier les messages et le périmètre avant d’autoriser la livraison |
| P2 · 6 à 10 | Décalage entre prérequis, sélection, reprise et repli | Partager les règles d’éligibilité et expliciter la politique transitive |
| P2 · 11 | La suite CLI n’exerce plus une interruption critique | Déclencher le test sur l’état durable du registre |

## Mesure immédiate

Dans le bloc existant `automation.coordinator` de `.macc/macc.yaml`, définir `sync_unmerged_branches: false` si la récupération automatique des branches locales est facultative. La fusion des branches est [active par défaut](../../core/src/config/mod.rs#L410). Dans le cas `quote-off`, le brouillon reste sur sa branche. Dans `history-off`, le même texte déjà présent sur `main` fait encore passer A à `merged`. La [lecture de l’historique](../../core/src/service/coordinator_workflow.rs#L1900) reste active. Contrôler les prérequis sur la branche cible après toute réécriture, avant de relancer la file.

## Publications à corriger en priorité

Les observations viennent de la CLI réelle. A, B et C désignent `FIX-001`, `FIX-002` et `FIX-003`. B dépend de A. La branche locale `release` porte la livraison candidate de B. Pour chaque comparaison, les cas `warm` font un premier `sync` intermédiaire, les cas `cold` s’en dispensent. Les deux séries ont les mêmes fichiers et les mêmes messages de commit avant la décision finale. Toutes les commandes `sync` de ces nouvelles reproductions sortent avec le code 0.

### 1 · P1 · Un verdict périmé autorise ou empêche la livraison de B

A exige le verdict agent `accepted`. Le résultat dépend du moment où MACC a observé A pour la première fois.

| Verdicts successifs de A sur main | Avec sync intermédiaire | Sans sync intermédiaire |
|---|---|---|
| accepted puis rejected | A reste accepted, B publiée | A rejected, B reste todo |
| rejected puis accepted | A reste rejected, B bloquée | A accepted, B publiée |

Même à froid, un second commit de livraison de A sans verdict ou avec un verdict invalide hérite de l’ancien `accepted` et B est publiée. Ces cas concernent la porte évaluée par un agent. Le scénario antérieur de porte humaine en attente reste correctement bloqué.

[La lecture](../../core/src/coordinator/commit_reconciler.rs#L205) retient séparément le premier commit et le premier verdict interprétable. [Les tâches terminales](../../core/src/coordinator/commit_reconciler.rs#L242) échappent à [la mise à jour du verdict](../../core/src/coordinator/commit_reconciler.rs#L373). Le [calcul de satisfaction](../../core/src/coordinator/model.rs#L1268) réutilise la valeur enregistrée.

**Correction attendue.** Conserver ensemble la révision livrée et son verdict. À chaque changement de révision, actualiser la preuve même si A est déjà livrée. Un verdict manquant ou illisible sur cette révision exige une vérification. Vérifier les deux ordres du tableau avec et sans redémarrage, sans effacer un blocage opérateur explicite.

### 2 · P1 · Le registre autorise B après disparition de A de la référence

A est livrée sur `main`. Après synchronisation, la référence est ramenée au parent de cette livraison dans le dépôt jetable. Une branche de B est créée depuis cette nouvelle base. `sync` publie B. Dans `local-warm`, A et B sont `merged` alors que seul le fichier de B existe. Dans `external-warm`, A appartient à l’historique externe au PRD et le résultat est identique. Dans les deux témoins à froid, B reste `todo`.

Le [retrait des preuves](../../core/src/coordinator/commit_reconciler.rs#L129) traite les annulations reconnues. [Les identifiants externes](../../core/src/coordinator/commit_reconciler.rs#L157) et le [contrôle avant publication](../../core/src/coordinator/delivery_evidence.rs#L45) peuvent conserver une livraison dont le commit a disparu sans `revert`.

**Correction attendue.** Enregistrer l’origine de chaque preuve, la référence et le SHA. Pour les preuves Git, vérifier l’ascendance et les annulations sur la référence exacte avant sélection et publication. En cas de divergence, chercher une nouvelle preuve ou suspendre les dépendants avec un diagnostic. Conserver les preuves d’une autre nature et les données de travail. Tester aussi le changement de branche et une nouvelle livraison valide.

### 3 · P1 · Un exemple de syntaxe peut provoquer une fusion automatique

Dans `quote`, une branche contenant le seul fichier `draft` et le message suivant est fusionnée dans `main`. A passe à `merged`.

```text
Describe format

Example only: use [macc:task FIX-001] in a future commit.
```

Dans `plain`, remplacer le fragment entre crochets par `FIX-001` laisse A à faire et le fichier hors de `main`. Le [parseur](../../core/src/commit_message.rs#L312) reconnaît une balise en milieu de phrase. [La preuve de livraison](../../core/src/commit_completion.rs#L9) et [l’examen de la branche](../../core/src/coordinator/commit_reconciler/branch_sync.rs#L133) l’acceptent.

**Correction attendue.** Réserver les balises de livraison à un bloc final structuré avec une balise par ligne. Limiter les formats historiques à leurs formes explicites. Tester citations, exemples multilignes, brouillons et messages réellement émis par MACC. Une mention ambiguë doit laisser la branche intacte.

### 4 · P1 · Deux identifiants contradictoires sont acceptés sur la référence

Le sujet `feat: FIX-002 - description` est suivi de deux lignes `[macc:task FIX-002]` et `[macc:task FIX-001]`. Sur une branche candidate, MACC refuse ce commit (`contradiction-branch`). Déjà sur `main`, il crédite A et permet la publication de B (`contradiction-main`).

[La dernière balise remplace la précédente](../../core/src/commit_message.rs#L356). [L’index historique](../../core/src/commit_completion/history.rs#L127) reçoit un seul identifiant. [La branche candidate](../../core/src/coordinator/commit_reconciler/branch_sync.rs#L150) vérifie les contradictions.

**Correction attendue.** Partager un seul parseur de preuve pour la référence, les branches, les reçus de reprise et les dépendances externes. En cas de contradiction, afficher le SHA et les identifiants et suspendre toute attribution de crédit. Tester les deux ordres de balises.

### 5 · P1 · La fusion automatique accepte un fichier explicitement interdit

Dans `scope`, A déclare `allowed_paths: ["src/foo/**"]` et `forbidden_paths: ["unrelated"]`. La seule modification de la branche est la création de `unrelated`. Le fichier arrive sur `main` et A est `merged`. Le périmètre est bien présent dans SQLite.

[Le contrôle d’autorisation](../../core/src/coordinator/commit_reconciler/branch_sync.rs#L182) et [la comparaison de l’arbre Git](../../core/src/coordinator/commit_reconciler/branch_sync.rs#L347) vérifient l’identité de la livraison sans faire respecter le périmètre. MACC sait déjà [identifier un chemin hors périmètre](../../core/src/coordinator/precondition_scope.rs#L85) dans ses diagnostics.

**Correction attendue.** Vérifier les chemins de chaque commit par tâche puis le résultat intégré, avec les deux côtés des renommages, suppressions et fichiers partagés. Une interdiction explicite doit empêcher la publication automatique et indiquer les chemins à examiner. En l’absence de périmètre déclaré, conserver le comportement des projets existants.

## Dépendances et planification

### 6 · P2 · Après annulation de A, la chaîne A → B → C reste ouverte pour C

Dans `transitive`, A et B sont livrées sur `main`, puis `git revert --no-edit HEAD^` annule A. La synchronisation remet effectivement A à `todo`, conserve B à `merged` et publie C. C dépend uniquement de B. La [propagation des prérequis non satisfaits](../../core/src/coordinator/task_selector.rs#L654) réexamine les portes humaines, sans appliquer cette règle aux livraisons ordinaires.

**Politique à préciser.** Si les prérequis doivent rester valides transitivement, conserver le fait historique que B a été livrée et suspendre sa capacité à débloquer C. Une nouvelle preuve de A ou une revalidation explicite de B doit lever cette suspension. Le test démontre la publication de C, sans établir que son contenu est inutilisable.

### 7 · P2 · Le diagnostic de sélection contredit la configuration du projet

Dans `selector`, la référence configurée est `main` et la limite de l’outil vaut zéro. Avec `--enabled-tools-json '["codex"]' --default-tool codex`, `select-ready-task` renvoie `FIX-001 Work codex master`. Ajouter `--max-parallel-per-tool-json '{"codex":0}'` fait disparaître la sélection. [La commande](../../core/src/service/coordinator_workflow.rs#L2801) reconstruit les paramètres séparément du [dispatch](../../core/src/coordinator/control_plane/dispatch.rs#L139).

**Correction attendue.** Partager les paramètres effectifs du projet et appliquer ensuite les options explicites. Identifier clairement une simulation indépendante du projet. Ce cas démontre un diagnostic erroné, sans lancement de worker.

### 8 · P2 · La reprise entre dans le démarrage alors que seules des validations restent ouvertes

La sonde `audit_resume` utilise une décision externe en attente sur CHECK et aucun travail prêt. Sans porte supplémentaire, la CLI restaure le PRD 2/2, montre la décision et sort avec le code 0. Ajouter un sujet S livré et une porte G en `waiting_approval` ou `expired` mène au contrôle de démarrage. Sur cette installation de test sans autorité O2 activée, le message devient `SQLite authority is not active` et le code passe à 1. Le test établit l’entrée dans le mauvais parcours. Il ne démontre aucun démarrage de worker.

[La condition de reprise](../../core/src/prd_queue/recovery.rs#L639) attend la chaîne `pending_approval`. Le modèle utilise [deux autres états](../../core/src/coordinator/model.rs#L1131).

**Correction attendue.** Utiliser le prédicat du modèle et vérifier la présence d’une tâche exécutable. Afficher les attentes courantes et conserver le réveil si rien ne peut démarrer. Tester les deux états avec et sans travail indépendant.

### 9 · P2 · Le repli des phases review et fix choisit un outil limité à zéro

Après une erreur de quota E602 sur A, avec repli désactivé et plafond zéro sur B, `audit_fallback` obtient `Some("tool-b")` et aucun délai dans les deux phases. Cette sonde mesure l’outil retenu par le gestionnaire. Aucun appel fournisseur n’a été effectué.

[La préparation](../../core/src/coordinator/control_plane/base.rs#L791) transmet la priorité des outils. [Le repli](../../core/src/coordinator/control_plane/phase_handoff.rs#L67) examine les temporisations puis [l’exécuteur de phase](../../core/src/coordinator/control_plane/phase_runner.rs#L70) privilégie la surcharge enregistrée. Le [sélecteur normal](../../core/src/coordinator/task_selector.rs#L956) prend aussi en compte les plafonds.

**Correction attendue.** Unifier les règles de sélection et les revérifier à la réservation. Tester séparément repli désactivé, outil indisponible, plafond zéro, capacité saturée et capacité libre. Conserver le travail et afficher la prochaine échéance si aucune solution n’est admissible.

### 10 · P2 · La continuité choisit un PRD dont la seule tâche est différée

Dans `audit_delayed`, le premier PRD attend un prérequis externe. Le deuxième contient une unique tâche conservée et différée à 2099. Le troisième exige la livraison du précédent. Le quatrième contient FREE, indépendante du blocage. Le sélecteur de tâches refuse la tâche différée. Le sélecteur de PRD renvoie pourtant `Some(1)`, le deuxième lot. Le [test témoin](../../core/src/prd_queue/continuity/external_tests.rs#L77) atteint le quatrième lorsque le deuxième est bloqué par dépendance.

[La recherche entre PRD](../../core/src/prd_queue/continuity.rs#L160) omet la temporisation que [le sélecteur effectif](../../core/src/coordinator/task_selector.rs#L145) contrôle. La sonde établit le mauvais choix de lot, sans démontrer une boucle infinie.

**Correction attendue.** Partager un calcul d’éligibilité en lecture seule incluant délais, budget de tentatives, outils, ressources et dépendances. Vérifier le choix de FREE puis le retour au deuxième PRD à échéance, sans contourner le troisième.

## Fiabilité des tests

### 11 · P2 · Le test de redémarrage après écriture du registre ne provoque plus l’interruption

`cold_start_after_registry_publication` échoue dans la suite puis seul. Le [test](../../cli/tests/supervisor_handoff.rs#L170) exige un arrêt par signal 9. [Le simulateur](../../cli/tests/support/handoff/interrupt.sh#L8) attend encore une commande commençant par `log --format=` et finissant par `main`. [Git reçoit désormais](../../core/src/git/history.rs#L25) des options supplémentaires, le SHA de la branche et `--`. La synchronisation se termine donc normalement avant l’assertion.

**Contre-épreuve.** Dans le seul projet jetable du test, j’ai adapté le motif du simulateur à la forme actuelle en vérifiant que le sixième argument correspond au SHA de `refs/heads/main`. Le même binaire a alors réussi le test, y compris les assertions sur le worker redémarré et l’accusé de réception. Le test original reste en échec dans le dépôt.

**Correction attendue.** Déclencher l’interruption sur la preuve durable de l’écriture de l’affectation, avec le contrôle de filiation du processus existant. Garder la résolution par SHA.

## Couverture et reproduction

| Suite sur la révision d’origine | Réussis | Échecs | Ignorés |
|---|---:|---:|---:|
| Cœur, filtres coordinator, prd_queue, supervisor et session_store | 1 278 | 0 | 1 |
| CLI, 12 suites d’intégration | 93 | 1 | 0 |
| TUI, filtres coordinator et supervisor | 41 | 0 | 0 |
| Web, 75 fichiers Vitest | 375 | 0 | 0 |
| **Total** | **1 787** | **1** | **1** |

Le test ignoré est une mesure facultative de latence de publication. Les scripts shell, les expériences en dépôts temporaires et la contre-épreuve du simulateur sont comptés séparément.

- Le [jeu de régression existant](coordinator_sync.py) couvre la porte humaine en attente, les branches mixtes, le blocage concurrent, les registres SQLite, JSON et dual-write, le tag homonyme, l’annulation simple, deux fusions successives, le conflit, les champs retirés du PRD et les deux scénarios de processus. Le conflit produit le code 9. Le blocage concurrent persiste. Après ajout d’un ancien heartbeat, `ps` conserve le signal courant, le groupe observé, le claim et la session distincts.
- Le [nouveau script CLI](coordinator_delivery.py) crée 19 dépôts temporaires avec Git et SQLite, puis les supprime. Il affiche une ligne JSON par observation. Les tâches sont décrites par le couple état et verdict. La liste `main` est lue directement dans Git. Le code de sortie du script mesure son exécution. Les résultats se lisent dans les lignes produites.
- Les [trois sondes Rust](coordinator_probes.patch) s’ajoutent uniquement à une copie isolée pour reproduire les constats 8 à 10. Les sorties `audit` contiennent les choix observés. La réussite technique des sondes indique que les scénarios ont été exécutés.
- Les tests CLI ciblent les livraisons, précontrôles, processus, reprises dev, review et test, décisions, transitions de PRD, transfert et intervention du superviseur. Les tests Web incluent [les actions de console et la visibilité du superviseur](../../web/src/pages/ops/Console.test.tsx#L35). Le [TUI](../../tui/src/coordinator_live.rs#L162) réserve une ligne distincte aux interventions. Un superviseur affiché ne suffit pas à confirmer l’activité d’un worker.
- Sept scripts de `automat/tests` ont réussi. Ils couvrent les preuves de livraison, le refus des portes humaines, les préconditions, les quotas, le résultat terminal, la reprise après indisponibilité et la conservation des événements hors ligne.
- L’audit porte sur Linux, des dépôts temporaires et des fournisseurs simulés. Il ne mesure ni les délais d’une session réelle, ni les quotas distants, ni la résistance à une coupure système. Il ne couvre pas l’intégralité du workspace ou tous les navigateurs.

### Rejouer depuis la racine de MACC

```bash
cargo build --locked --offline -p macc-cli
python3 -B docs/audits/coordinator_sync.py target/debug/macc
python3 -B docs/audits/coordinator_delivery.py target/debug/macc
```

Pour isoler les sondes du code produit, partir de la révision auditée et utiliser un binaire de cette même révision.

```bash
set -e
audit_dir=$(mktemp -d)
git archive 2822479146e2301bf2e20b3973aa87676ffefc76 | tar -x -C "$audit_dir"
export AUDIT_CLI="$PWD/target/debug/macc"
patch_file="$PWD/docs/audits/coordinator_probes.patch"
(
  cd "$audit_dir"
  git apply "$patch_file"
  CARGO_PROFILE_TEST_DEBUG=0 cargo test --offline --locked -p macc-core --lib -j2 -- \
    audit_resume audit_fallback audit_delayed --nocapture --test-threads=1
)
```


### Suites automatisées de la révision d’origine

Lancer les commandes séparément. La suite CLI retourne un échec au point 11.

```bash
cargo test --locked --offline -p macc-core --lib -j2 -- coordinator prd_queue supervisor session_store --test-threads=3
cargo test --locked --offline -p macc-cli -j2 --no-fail-fast \
  --test completion_reconciliation --test coordinator_dev_retry --test coordinator_preflight_only \
  --test coordinator_ps --test coordinator_review_retry --test coordinator_stop \
  --test coordinator_test_retry --test decision_response_modes --test prd_file_reconciliation \
  --test prd_queue_transition --test supervisor_handoff --test supervisor_intervention -- --test-threads=2
cargo test --locked --offline -p macc-tui --lib -j2 -- coordinator supervisor --test-threads=2
(cd web && npm test -- --maxWorkers=2 --testTimeout=20000)
```
