# Audit du coordinateur MACC · 30 décembre 2026

**Avis de livraison — suspendre la publication automatique par `sync` jusqu’à correction des contrôles P1.** Une seule tâche éligible a suffi pour publier sur la branche locale de référence le code d’une tâche bloquée et un essai sans rapport. Une autre reproduction a franchi une approbation humaine encore ouverte. Aucun dépôt distant n’a été modifié.

Sources examinées sur la base de `75955ebe`, avec les changements de reprise du superviseur depuis enregistrés dans `ff11eb37`. Les observations concernent ce code, sans hypothèse sur le binaire installé dans les projets utilisateurs. Les scénarios utilisent des dépôts Git temporaires sous Linux. Les tests de reprise utilisent les doubles de test du projet. Aucun fournisseur réel ni projet de production n’a été sollicité.

**Bilan.** Douze défauts reproduits, dont sept P1. Trois autres risques identifiés par inspection. Les deux derniers scénarios reproduits utilisent un état SQLite simulé et un processus témoin.

## Mesures immédiates

- Dans la configuration existante, mettre `automation.coordinator.sync_unmerged_branches` à `false`. Cela désactive l’intégration des branches locales par `sync`. La lecture de l’historique de la branche de référence reste active.
- Éviter les mutations concurrentes pendant une synchronisation. Pour les nouveaux projets, préférer SQLite. Pour les projets JSON ou mixtes, sauvegarder et comparer les deux registres avant toute migration. Changer simplement de mode peut masquer l’état le plus récent.
- Pour les séries déjà lancées, vérifier les tâches livrées alors qu’une approbation est en attente, les commits annulés et les blocages opérateur récents. Comparer les fichiers présents sur la référence aux preuves de livraison.

## Constats reproduits

Les noms entre parenthèses correspondent aux sorties du [script de reproduction](coordinator_sync.py). A désigne `FIX-001` et B désigne `FIX-002`. P1 signale un risque de livraison indue ou de perte d’état. P2 signale un résultat incorrect, une reprise inutile ou une politique appliquée de façon incohérente.

### 1 · P1 · Une tâche dépendante passe avant l’approbation humaine (`approval`)

A est livrée. Une porte `human_approval` exige l’aval du rôle OWNER sur A. B dépend exclusivement de cette porte. Après ajout d’un commit pour B sur `release`, le second `sync` a intégré son fichier à `main` et marqué B `merged`. La porte reste `waiting_approval`. Le même défaut se produit avec une dépendance ordinaire encore `todo`.

Le [sélecteur de tâches](../../core/src/coordinator/task_selector.rs#L149) contrôle les dépendances. La [sélection pour la fusion](../../core/src/coordinator/commit_reconciler.rs#L487) écarte la porte elle-même et vérifie l’état de B sans vérifier son autorisation de livraison.

**Correction et critère de sortie.** Partager les contrôles de livraison entre le chemin normal et la synchronisation, y compris les décisions, validations et approbations liées à la révision. Tester une porte en attente, refusée, expirée et approuvée. Seule la dernière doit permettre de publier B.

### 2 · P1 · MACC publie toute la branche à partir d’un seul commit reconnu (`mixed`)

Après `block-task` sur A, une branche contient successivement le travail de A, la livraison de B et un essai sans identifiant. Les trois fichiers arrivent sur `main`. Le registre affiche A `blocked` et B `merged`. Un essai isolé après un seul commit éligible suffit également. Une branche portant seulement A bloquée est bien ignorée.

L’option est [active par défaut](../../core/src/config/mod.rs#L675). MACC [énumère les branches locales](../../core/src/coordinator/commit_reconciler.rs#L401), filtre les identifiants puis [fusionne la branche entière par son nom](../../core/src/coordinator/commit_reconciler.rs#L506). Le filtre sur les travaux conservés protège certains cas, sans garantir la provenance du reste du contenu.

**Correction et critère de sortie.** Séparer découverte et publication. Lier l’autorisation au SHA exact, à la base, aux tâches et au contenu complet du diff. Si un commit est inconnu, bloqué ou ajouté après vérification, présenter le diff et conserver la référence intacte. Tester aussi le déplacement de la branche entre analyse et fusion.

### 3 · P1 · Un blocage opérateur confirmé disparaît pendant une fusion SQLite (`concurrent`)

Un hook Git temporaire suspend la fusion privée de A. Pendant la pause, `block-task` sur B réussit. Une autre connexion SQLite lit B `blocked`. Après reprise, `sync` sort avec 0, A est `merged` et B est revenue à `todo`. Le hook ne modifie aucune donnée MACC.

Le [service](../../core/src/service/coordinator_workflow.rs#L2091) charge toutes les tâches, effectue la fusion puis sauvegarde l’ancien ensemble. La [transaction SQLite](../../core/src/coordinator_storage.rs#L2338) compare [certaines révisions opérateur](../../core/src/coordinator_storage/operator.rs#L225). Cette protection n’a pas couvert le blocage observé.

**Correction et critère de sortie.** Après publication, écrire uniquement les tâches concernées sous condition de révision et recalculer les dépendances depuis l’état courant. Conserver un reçu de publication pour reprendre après conflit sans fusionner deux fois. Tester B bloquée, ajoutée ou réaffectée pendant la fusion de A. Tester aussi un blocage de A avant publication.

### 4 · P1 · Le mode mixte réimporte un registre vide (`dual-write`)

Avec `storage_mode: dual-write` et les options de miroir par défaut, `sync`, puis `block-task` sur A, puis `sync` font passer A de `todo` à `blocked` puis à `todo`. Aucun concurrent. Le fichier JSON était absent. Avec SQLite seul, A reste bloquée. Un contrôle séparé avec `json_compat: true` a aussi conservé le blocage dans cette séquence.

Le [service de synchronisation](../../core/src/service/coordinator_workflow.rs#L1897) [importe le JSON dans SQLite](../../core/src/coordinator_storage.rs#L2723) à chaque passage. L’[export inverse](../../core/src/service/coordinator_workflow.rs#L1924) dépend d’une option désactivée par défaut.

**Correction et critère de sortie.** Définir une source de vérité durable. Importer à l’initialisation uniquement si le stockage est vierge. Refuser un miroir obsolète ou absent comme source de remplacement. Vérifier la conservation des blocages, tentatives, affectations et verrous après deux synchronisations et un redémarrage.

### 5 · P1 · Deux registres incompatibles en mode JSON (`json`)

Sur un PRD neuf de deux tâches, `sync` sort avec 0. Le registre JSON contient `tasks: []`, le statut ne retrouve aucune tâche et SQLite contient A et B à faire.

La [lecture](../../core/src/coordinator/control_plane/base.rs#L418) et l’[écriture du registre](../../core/src/coordinator/control_plane/base.rs#L579) reçoivent une table d’options vide. Le [résolveur](../../core/src/coordinator/state.rs#L691) choisit alors SQLite. La [suite du traitement](../../core/src/service/coordinator_workflow.rs#L1973) utilise le mode configuré.

**Correction et critère de sortie.** Résoudre le stockage une seule fois par commande. Tester que `sync`, `status`, la sélection et la reprise voient les deux mêmes tâches pour chaque mode pris en charge.

### 6 · P1 · Un tag homonyme fournit une fausse preuve de livraison (`tag`)

Un tag `main` pointe sur un commit de A absent de la branche `main`. La branche de travail a été supprimée et la fusion automatique désactivée. Après `sync`, A est `merged` sans son fichier dans HEAD.

Le [nom court de la référence](../../core/src/service/coordinator_workflow.rs#L1962) est [passé à Git](../../core/src/coordinator/commit_reconciler.rs#L106). Une révision ambiguë peut se résoudre sur le tag. Cette lecture est aussi [utilisée avant dispatch](../../core/src/coordinator/delivery_evidence.rs#L16).

**Correction et critère de sortie.** Résoudre explicitement `refs/heads/<branche>` et utiliser son SHA vérifié pendant toute l’opération. Faire échouer clairement une référence introuvable. Tester le tag homonyme avec et sans branche locale du même nom.

### 7 · P1 · Une livraison annulée est considérée acquise (`revert`)

Sur `main`, créer la livraison de A puis exécuter `git revert --no-edit HEAD` avant la première synchronisation. Le fichier a disparu. MACC classe A `merged`. Des dépendants peuvent donc démarrer sans la modification requise.

Le [parseur](../../core/src/commit_completion.rs#L26) ignore le message d’annulation. Le [parcours de l’historique](../../core/src/coordinator/commit_reconciler.rs#L190) retrouve toujours la livraison antérieure. La recherche d’identifiants entre PRD suit le même principe.

**Correction et critère de sortie.** Traiter une annulation ciblée comme une invalidation de la preuve tant qu’aucune nouvelle livraison vérifiée ne la remplace. En cas d’ambiguïté, demander une vérification. Couvrir annulation, annulation de l’annulation, nouvelle livraison et dépendance entre PRD.

### 8 · P2 · La première fusion invalide la seconde (`multiple`)

Deux branches partent de la même base et modifient des fichiers distincts. A est livrée, B reste à faire. Le journal indique `merge_failed` et l’événement de publication indique `base_moved`. Aucun concurrent n’est intervenu.

L’[espace d’intégration](../../core/src/coordinator/commit_reconciler.rs#L420) est acquis une fois. Sa [réinitialisation](../../core/src/coordinator/integration.rs#L199) revient au SHA initial, alors que la publication de A a déplacé la branche. Le [contrôle de concurrence](../../core/src/coordinator/integration.rs#L272) refuse donc B à juste titre.

**Correction et critère de sortie.** Après chaque succès, repartir du SHA publié en revérifiant la référence. Garder le refus en cas de déplacement externe. Tester deux branches disjointes, deux branches qui se chevauchent et un changement concurrent de la référence.

### 9 · P2 · Un conflit de fusion se termine avec le code 0 (`conflict`)

La branche et `main` ajoutent deux contenus différents au même chemin. Aucun travail n’est intégré. La CLI annonce le chemin du journal et sort avec succès. Seul le journal révèle `merge_failed`. Le scénario précédent produit aussi un succès partiel invisible en sortie standard.

Le [résultat par branche](../../core/src/coordinator/commit_reconciler.rs#L519) devient un [événement d’avertissement](../../core/src/service/coordinator_workflow.rs#L2163). Une automatisation qui vérifie le code de retour continue sans connaître l’échec.

**Correction et critère de sortie.** Distinguer branche ignorée, conflit, base déplacée et succès. Renvoyer un résultat partiel structuré, afficher les branches et chemins concernés et émettre un code non nul si une publication tentée échoue. Afficher le même résultat dans les clients.

### 10 · P2 · Les champs supprimés du PRD persistent dans le registre (`contract`)

Après un premier `sync`, retirer cinq champs du PRD, enregistrer le changement dans Git puis synchroniser. La charge SQLite conserve `acceptance_criteria`, `change_scope` et `tests`. Les champs `description` et `steps` disparaissent correctement. L’écart est prouvé dans le registre. Son influence sur le prompt final dépend de la source lue par chaque phase.

La [projection](../../core/src/coordinator/control_plane/base.rs#L451) clone l’ancienne tâche puis [retire une liste partielle de champs](../../core/src/coordinator/control_plane/base.rs#L496) avant de recopier le PRD.

**Correction et critère de sortie.** Reconstruire le contrat depuis la définition approuvée et conserver explicitement les seules données d’exécution. Tester ajout, modification et suppression des champs, y compris les extensions. Vérifier la préservation des compteurs et du travail conservé.

### 11 · P2 · Un ancien heartbeat peut rendre la phase courante artificiellement inactive (`heartbeat`)

Dans un registre de test, la phase `fix` démarre avec un heartbeat récent et un PID vivant. La CLI affiche `alive · 0s`. Seul changement, ajout d’une observation de la phase `dev` vieille de 900 secondes avec la même affectation et le même run. La CLI affiche alors `stale · 900s`. C’est le cas d’une nouvelle phase avant sa première observation dédiée. Aucune interruption réelle de worker n’a été provoquée.

La [projection SQLite](../../core/src/coordinator_storage/heartbeats.rs#L54) filtre sur la tâche, l’affectation et le run. Elle écrase le signal courant sans vérifier la phase ni l’âge du signal déjà connu. Cette projection alimente [la vue en direct](../../core/src/coordinator_storage/reader.rs#L88) et [la politique d’inactivité](../../core/src/coordinator/control_plane/base.rs#L2381). L’effet démontré porte sur `ps`. Le risque de relance ou de blocage injustifié dépend de la politique configurée.

**Correction et critère de sortie.** Associer la mesure à la phase et à la tentative courantes. Refuser les observations antérieures au début de la phase et empêcher tout recul de l’horodatage valide. Tester le passage de `dev` à `fix` et deux tentatives successives de `fix`, y compris un ancien événement arrivé en retard.

### 12 · P2 · La commande `ps` affiche de mauvais identifiants (`heartbeat`)

Dans la même simulation, le processus témoin appartient à un groupe différent de son PID. L’affectation vaut `C` et la session vaut `SESSION`. La colonne CLAIM ID indique `SESSION`. La colonne PGID recopie le PID, différent du groupe mesuré par le système.

Le [groupe est déduit du PID](../../core/src/service/coordinator_workflow.rs#L1396) et [l’identifiant est lu dans la session](../../core/src/service/coordinator_workflow.rs#L1429). Un opérateur risque de diagnostiquer le mauvais processus. Ce test n’établit aucun envoi de signal erroné.

**Correction et critère de sortie.** Afficher le véritable `claim_id`, distinguer la session et lire le groupe du processus vérifié. Afficher une valeur inconnue lorsque l’identité ne peut plus être établie. Comparer les colonnes au registre et au système pour un processus chef de groupe, un enfant et un processus terminé.

## Risques P2 relevés par inspection

Ces points demandent des tests ciblés avant de conclure à un incident utilisateur.

### 13 · La reprise compare un état d’approbation inexistant

Avec une décision en attente, aucun autre travail possible et une porte en attente, [la condition d’arrêt de `resume`](../../core/src/prd_queue/recovery.rs#L637) recherche `pending_approval`. Le [modèle](../../core/src/coordinator/model.rs#L1058) utilise `waiting_approval` et `expired`. Le code peut effacer la pause et redémarrer sans tâche éligible. Utiliser `is_awaiting_approval()` et tester les deux états en présence d’une autre décision ouverte. Vérifier qu’aucun nouveau processus ne démarre.

### 14 · Le changement d’outil en revue ou correction échappe à la politique du dispatch

Le [dispatch](../../core/src/coordinator/control_plane/dispatch.rs#L152) tient compte des plafonds et de l’activation du repli. En cas d’indisponibilité, [la reprise de phase](../../core/src/coordinator/control_plane/base.rs#L856) transmet la liste de priorité à [un choix fondé sur la temporisation](../../core/src/coordinator/control_plane/phase_handoff.rs#L67). La [surcharge enregistrée](../../core/src/coordinator/control_plane/phase_runner.rs#L70) prend ensuite la priorité. Ce chemin ne vérifie pas lui-même `rate_limit_fallback_enabled` ni la capacité de l’outil de remplacement.

Partager la politique de sélection et distinguer le maintien du worker de l’attribution d’un nouvel outil. Simuler une limite de débit pendant `review` et `fix` avec repli désactivé, outil B à zéro puis outil B saturé. Vérifier l’outil effectivement lancé et la durée d’attente.

### 15 · La recherche du prochain PRD peut retenir un lot non exécutable

[La recherche entre PRD](../../core/src/prd_queue/continuity.rs#L160) vérifie les dépendances, les ressources et les attentes externes. Le [sélecteur effectif](../../core/src/coordinator/task_selector.rs#L149) vérifie aussi la temporisation, les tentatives épuisées et la disponibilité d’un outil. Le premier lot retenu peut ainsi ne rien lancer, alors qu’un lot ultérieur possède une tâche indépendante.

Partager le calcul d’éligibilité en lecture seule. Tester trois PRD avec une attente externe, une tâche différée puis une tâche immédiatement exécutable. Vérifier aussi `requires_previous_prd_completion` et le retour au lot différé.

## Superviseur, exécution et interfaces

- **Transmission après publication.** Les tests de [fusion des travaux conservés](../../core/src/coordinator/repair_handoff_tests.rs#L789) passent pour le conflit résolu, le conflit persistant, les modifications tardives et le même chemin modifié dans l’index et sur disque. Le [contrôle de reprise](../../core/src/coordinator/repair_handoff/published.rs#L32) lie le reçu à la référence et au contenu. Les [tests du projet](../../cli/src/commands/supervisor_runtime/repair/published.rs#L112) s’exécutent sur le contenu combiné final dans une copie isolée. Avec les seuls tests activés, cela ne prouve pas que le commit intermédiaire et l’index passent séparément. Ajouter un scénario où une modification non indexée masque une erreur du commit avant toute publication autonome de ce commit.
- **Phases et événements.** Les tests examinés couvrent les reprises conservées, les changements de contexte, les limites de revue et les attentes externes. Le [test hors ligne du performer](../../automat/tests/test_offline_terminal_event.sh) a conservé le résultat terminal et son affectation malgré une erreur d’écriture. Les durées de heartbeat d’un fournisseur réel restent à mesurer en situation.
- **Clients.** La [console Web](../../web/src/pages/ops/Console.tsx#L573) utilise la [politique d’activation des commandes](../../web/src/coordinatorState.ts#L35). Le [TUI](../../tui/src/coordinator_live.rs#L162) et le [Web](../../web/src/pages/ops/Console.tsx#L876) réservent une ligne au superviseur. Une intervention affichée ne suffit donc pas à établir qu’un worker est actif. Les constats de publication et d’état se traitent dans le cœur commun, indépendamment de l’adaptateur.

## Ordre de correction proposé

1. Neutraliser l’import automatique risqué et centraliser la vérification des livraisons, de la référence et des approbations. Couvrir les cas 1, 2, 6 et 7.
2. Garantir les mises à jour conditionnelles par tâche et l’unicité du registre. Couvrir les cas 3 à 5 avec concurrence et redémarrage.
3. Corriger la publication de plusieurs branches et la remontée des erreurs. Reconstruire proprement la définition des tâches. Couvrir les cas 8 à 10.
4. Unifier les règles de reprise et de sélection. Corriger les mesures et identifiants des cas 11 et 12. Transformer les hypothèses 13 à 15 en tests avant de modifier les politiques.

## Reproduction et vérification

Depuis la racine du dépôt sous Linux, avec Git, Python 3 et les dépendances Rust disponibles localement, exécuter les commandes suivantes.

```bash
cargo build --locked --offline -p macc-cli
python3 docs/audits/coordinator_sync.py target/debug/macc
```

Le script affiche les observations et efface ses dépôts temporaires. Son code de sortie décrit l’exécution du script. Pour vérifier une correction, comparer les états et les fichiers affichés aux critères ci-dessus. Il ne lance ni coordinateur de production ni agent externe.

### Résultats des suites existantes

| Périmètre | Exécution | Résultat |
|---|---|---|
| Cœur | Binaire de tests local, filtres `coordinator`, `prd_queue`, `supervisor`, `session_store` | 1 247 réussites. Une mesure de performance facultative ignorée. 602 tests hors filtres |
| CLI | Cargo hors ligne, neuf suites d’intégration | 82 réussites, dont 21 sur la transmission au worker et 48 sur les interventions |
| TUI | Bibliothèque, filtres `coordinator` et `supervisor` | 41 réussites. 223 tests hors filtres |
| Web | Vitest, 75 fichiers | 373 réussites sur 374 au premier passage. Dépassement de 5 s du test d’accessibilité de `/welcome`. Les cinq tests du fichier passent en relance isolée avec le même délai |
| Performer | Sept scripts hors ligne | Sept succès, dont refus de porte humaine, quota, reprise après indisponibilité et conservation de l’événement terminal |

Les suites CLI retenues sont `coordinator_preflight_only`, `coordinator_review_retry`, `coordinator_dev_retry`, `coordinator_stop`, `coordinator_test_retry`, `prd_file_reconciliation`, `prd_queue_transition`, `supervisor_handoff` et `supervisor_intervention`. Les scripts sous `automat/tests` sont `test_completion_evidence.sh`, `test_human_gate_refusal.sh`, `test_precondition_markers.sh`, `test_quota_classification.sh`, `test_terminal_payload_construction.sh`, `test_provider_unavailable_resume.sh` et `test_offline_terminal_event.sh`.

Le test de refus d’une porte par le performer et la reproduction 1 passent par des chemins différents. Le premier empêche l’exécution de la porte comme tâche. Le second montre que la synchronisation peut publier sa dépendante sans lancer de performer. Il faut donc couvrir les effets Git et l’état du registre ensemble, en plus des tests de chaque composant.

Cet audit couvre les chemins examinés et les scénarios indiqués. Il ne constitue pas une validation intégrale du workspace, des clients sur navigateur réel, des fournisseurs distants ou des plateformes autres que Linux.
