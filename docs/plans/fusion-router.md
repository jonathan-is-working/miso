# Plan d'implémentation : Miso Fusion

> Statut : proposition, 2026-12-22. Sources : audit du code (routage, chat, interfaces), documentation publique d'un routeur multi-modèles de référence, changelog d'un CLI de référence.

## 0. Objectif

1. Le comportement actuel, qui économise les quotas, devient un **mode explicite `eco`** : `/eco`, `--eco` ou `routing.mode = "eco"`. Son comportement ne change pas.
2. Le mode par défaut devient **`fusion`**, un routeur qui raisonne d'abord sur la capacité. Il choisit à chaque tour :
   - un **niveau** : `standard`, `high` ou `max` ;
   - un **pattern** : `single`, `cascade` ou `critique` ;
   - des **rôles** : main, judge, critics, escalate et revise, répartis sur des profils.

### Ce que Miso fait mieux que le routeur de référence

| Routeur de référence | Miso Fusion |
|---|---|
| Une diversité de familles limitée au catalogue d'un seul fournisseur | Trois vrais harnesses et trois familles (Claude, GPT/Codex, Gemini/agy) : la critique est réellement croisée |
| « Un brouillon rejeté qui a modifié des fichiers n'est pas annulé » | Chaque passe est encadrée par des snapshots git : un brouillon rejeté est **annulé** (`restore_turn`) |
| Les juges sont « read-only » par convention | Le read-only est **vérifié** : snapshot avant et après chaque passe de revue, et si un relecteur écrit, ses modifications sont annulées et signalées |
| Une sélection apprise globalement, opaque | Un **apprentissage local**, par projet, sur tes propres résultats (taux d'acceptation des juges, `/undo`, changements d'agent manuels), affiché dans `miso stats` |
| Un budget en crédits | Des budgets sur **plusieurs abonnements** : quotas live, mise en pause d'un agent et bascule entre agents |
| On voit les modèles utilisés au survol | `/why` montre le plan, les signaux, les rôles, les verdicts et le coût de chaque passe |

### Hors périmètre

- Juge LLM des permissions.
- Sandbox maison.
- Fusion des sessions natives de plusieurs agents.
- Plus d'une ronde de revue par tour : c'est configurable, avec 1 par défaut.

---

## 1. Concepts et vocabulaire

```
Tier      = Eco | Standard | High | Max        (réglage utilisateur)
Pattern   = Single | Cascade | Critique        (choisi par tour)
Role      = Main | Judge | Escalate | Critic | Revise
Pass      = une exécution d'agent dans un tour (rôle + profil + état + usage)
TurnPlan  = pattern + profils par rôle + raison + coût estimé
Signals   = kind, scope, risk, continuation, langue… (calculés localement, sans LLM)
Verdict   = { verdict: accept|revise|reject, issues[{severity,file,line,message}], summary }
```

| Niveau | Patterns autorisés | Choix du main | Efforts |
|---|---|---|---|
| `eco` | Single | Chemin actuel : règles, dominance de quota, sticky, `cost_tier` bas | Ceux du profil |
| `standard` | Single | Le meilleur `class` pour les signaux ; le quota est une contrainte, pas l'objectif | Réglés par le selector |
| `high` | Single, Cascade, Critique quand les déclencheurs le justifient | Balanced par défaut ; frontier si `risk` ou `scope` est élevé | Judge medium, critics high |
| `max` | Cascade ou Critique dès qu'il y a écriture ; critique des réponses sans écriture si `risk` | Frontier | Max partout |

### Déclencheurs d'une revue

Une revue est lancée seulement si le niveau l'autorise et que l'une de ces conditions est vraie :
- le tour a écrit au moins `review_min_lines` lignes (20 par défaut, compté sur le diff de la passe) ;
- `risk` vaut `high` (sécurité, migration, concurrence, suppression de données, auth) ;
- `scope` couvre plusieurs fichiers ;
- le selector a répondu `review_worth: true`.

Et elle **n'est pas** lancée si l'apprentissage montre que, pour ce couple (kind, class du main), le juge accepte plus de 90 % du temps sur au moins 10 essais (voir la section I).

### Choix entre cascade et critique

- **Cascade** (niveau `high`, scope modéré) : le main est un profil `fast` ou `balanced`. Un seul juge relit, puis Miso escalade si besoin.
- **Critique** (niveau `max`, `risk` élevé, ou plus de 3 fichiers en `high`) : le main est fort. Deux critiques des deux autres familles relisent, puis le main révise.

---

## 2. Configuration (rétrocompatible)

```toml
[routing]
mode = "fusion"            # "fusion" | "eco"   (eco = ancien comportement exact)
tier = "standard"          # standard | high | max   (ignoré en eco)
review_min_lines = 20      # seuil d'écriture qui déclenche cascade/critique
review_rounds = 1          # rondes de revue max par tour
max_passes = 4             # garde-fou absolu par tour
review_diff_chars = 20000  # diff envoyé aux relecteurs (ils peuvent lire le repo eux-mêmes)
critics = 2                # nombre de critiques (familles différentes du main)
parallel_critics = true
learn = true               # gating adaptatif par les stats locales

[[profile]]
id = "codex-mini"
class = "fast"             # NOUVEAU : fast | balanced | frontier (validé)
cost_tier = "low"          # désormais validé : low | medium | high
roles = ["main", "judge"]  # NOUVEAU, optionnel : rôles autorisés (défaut : tous)
```

- `class` absent : Miso le déduit de `cost_tier` (low → fast, medium → balanced, high → frontier). S'il manque aussi, la valeur est balanced, avec un avertissement dans `miso doctor`.
- Sans section `[routing]`, le mode est `fusion` au niveau `standard`. L'entrée du CHANGELOG indique `routing.mode = "eco"` pour retrouver l'ancien comportement.

---

## 3. Architecture

```
src/fusion/
  mod.rs          Tier, Pattern, Role, TurnPlan, PassSpec (types purs, serde)
  signals.rs      fn signals(request, recent: &[Entry], repo: &RepoFacts) -> Signals
  policy.rs       fn plan(cfg, tier, signals, candidates, selector_hint, stats) -> TurnPlan
  roles.rs        choix déterministe judge/critics/escalate selon main + santé + quota
  prompts.rs      gabarits judge / critic / revise / escalate
  verdict.rs      fn parse_verdict(text) -> Result<Verdict, String>
  orchestrator.rs machine à états d'un tour multi-passes (sans I/O, testable)
  health.rs       cooldowns par agent (persistés)
  stats.rs        agrégation des Task/passes, gating adaptatif
```

**Flux d'un tour, en mode fusion.**

1. `send()` prend le snapshot de départ, puis appelle `decide_fusion()`, qui renvoie un `TurnPlan`.
2. L'orchestrateur reçoit le `TurnPlan` et lance la passe Main.
3. La passe Main se termine. Miso prend le snapshot de fin **de façon synchrone**, puis calcule le diff de la passe.
4. L'orchestrateur évalue les déclencheurs :
   - sans revue, le tour est terminé ;
   - en cascade, la passe Judge (aside, read-only vérifié) rend un `Verdict` :
     - `accept` : le tour est terminé ;
     - `revise` : la passe Escalate travaille sur le brouillon (profil plus fort, reçoit diff et issues) ;
     - `reject` : Miso appelle `restore_turn(draft)` et Escalate repart de zéro ;
   - en critique, les passes Critic, en parallèle et read-only vérifié, rendent chacune un `Verdict`. Ils sont fusionnés et dédupliqués par fichier et ligne, puis la passe Revise s'exécute (main, session reprise, issues fusionnées).
5. Le snapshot de fin du tour est la fin de la dernière passe. `/undo` annule toutes les passes d'un coup.

`eco` passe par `decide_with()`, qui ne change pas, et produit un `TurnPlan::single(decision)`. Il n'y a donc **qu'un seul chemin d'exécution**.

---

## 4. Plan par lots (de A à K)

Chaque lot forme un ou plusieurs commits Conventional Commits. Chaque lot se termine par `cargo test`, `cargo clippy --all-targets -D warnings` et `cargo fmt --check` qui passent. Les lots marqués 🔒 sont critiques, car ils touchent aux snapshots, à l'annulation ou à des écritures concurrentes : ils passent par `reviewer` avant d'être terminés.

### A. Fondations (prérequis, aucun changement visible)

| # | Tâche | Fichiers | Vérification |
|---|---|---|---|
| A1 | Créer un helper `proc::run_with_timeout(cmd, stdin, timeout) -> Output` qui lit stdout et stderr dans des threads. Il remplace les 3 boucles copiées et corrige le blocage possible quand stderr n'est pas lu | nouveau `src/proc.rs`, `selector.rs:430`, `quotas.rs:84`, `main.rs:903` | Test : un enfant qui écrit 200 Ko sur stderr se termine sans timeout |
| A2 | Sélecteur agy : prompt via stdin ou fichier temporaire au lieu d'argv | `selector.rs:392` | Test unitaire sur la commande construite |
| A3 | `Status::Suspect` quand le code de sortie est 0 sans événement de fin ; `Reply.state` reste Done, mais avec une note | `supervisor.rs:337`, `sessions.rs` | Test supervisor |
| A4 🔒 | API de snapshot de fin **synchrone** pour l'orchestrateur (`snapshot::take` appelé dans `finish` avant l'enchaînement). `/undo` attend un snapshot de fin en cours au lieu de passer par `restore` | `turn.rs:525,569`, `commands.rs:799-840` | Test : `/undo` juste après la fin garde une modification humaine |
| A5 🔒 | `/redo` tient compte de la dérive : nouvelle `restore_turn(undo_end, before_undo)`, qui garde les fichiers modifiés depuis l'undo | `commands.rs:868`, `snapshot.rs` | Test sur un repo temporaire |
| A6 | Découper `decide_with` (218 lignes) en `admissible()`, `apply_quota()`, `apply_sticky()` et `select_auto` ; ajouter des tests de `decide_with` (aucun aujourd'hui) | `main.rs:500-716` | Nouveaux tests ; comportement identique |
| A7 | Extraire de `start()` (260 lignes) une `launch_pass(&PassSpec, env) -> Job` réutilisable, où `PassSpec { profile, prompt, read_only, aside, resume: bool }` | `turn.rs:168` | Les tests existants passent ; `/ask` et `/review` passent par `launch_pass` |
| A8 | Cache de quotas avec un TTL de 45 s, invalidé par `rate_limit_event` | `limits.rs` | Test unitaire avec une horloge injectée |

### B. Modes et niveaux (le mode eco passe derrière une commande)

| # | Tâche | Fichiers |
|---|---|---|
| B1 | `RoutingConfig { mode, tier, review_min_lines, review_rounds, max_passes, review_diff_chars, critics, parallel_critics, learn }`, avec serde par défaut et validation | `registry.rs` |
| B2 | Types `Tier` et `Pattern` dans `fusion/mod.rs` ; `Chat.tier: Tier` initialisé depuis la config | `fusion/mod.rs`, `chat/state.rs` |
| B3 | Commandes : `/eco` (bascule eco ↔ dernier niveau fusion), `/tier [standard\|high\|max]` (sans argument, ouvre un mini-panneau) et `/fusion` (alias de `/tier`) ; complétion et aide | `complete.rs:18`, `commands.rs:208` |
| B4 | Options : `--eco`, `--tier <t>` sur `miso`, `miso run` et `miso route` | `main.rs` |
| B5 | Statusline ou pied de page : `eco` ou `fusion·high`, à côté du niveau de permission ; Shift-Tab ne change pas, `Ctrl-F` fait défiler les niveaux | `draw.rs`, `input.rs` |
| B6 | **Golden tests** : en eco, `decide` produit exactement les mêmes `Decision` qu'avant sur un jeu de 20 prompts, avec des quotas simulés | `tests/eco_parity.rs` |

À l'issue de ce lot, eco = l'ancien comportement, et fusion·standard = le même chemin pour l'instant. Le lot C le change.

### C. Signaux, capacité et niveau Standard

| # | Tâche | Détail |
|---|---|---|
| C1 | `Profile.class` et `Profile.roles`, validation de `cost_tier`, déduction de `class` ; `miso doctor` affiche la colonne class | `registry.rs:137` |
| C2 | `signals.rs`, heuristiques pures et testées | `kind` : question, explain, edit, bugfix, refactor, feature, review, ops, détecté par mots-clés FR/EN, verbes et motifs (`stack trace`, `error:`, `fn `, chemins). `scope` : nombre de chemins cités, fichiers modifiés au tour précédent, mots « partout », « tous les ». `risk` : listes de mots (auth, token, migration, `DROP`, `rm -rf`, concurrence, unsafe, crypto). `continuation` : la fonction actuelle de `prompt.rs:237`. 40 tests de table au minimum |
| C3 | Prompt du selector en mode fusion : la requête, plus un **résumé des 3 derniers échanges** (user 300 caractères, réponse 300 caractères, fichiers touchés), plus les signaux, plus les candidats avec class, cost et quota | `selector.rs:312` : `build_prompt_fusion` |
| C4 | Schéma de réponse étendu, toujours rétrocompatible : `{selected_config_id, effort, reason, uncertain, review_worth?: bool}` | `selector.rs:271` |
| C5 | `policy::plan` pour Standard : filtre class ≥ required(signals) → quota ≥ `min_remaining_pct` (contrainte stricte) → pénalité douce sous `avoid_below_pct` → selector. Plus de dominance de quota en fusion | `fusion/policy.rs`, `main.rs` |
| C6 | **Coût de changement d'agent** : le sticky est conservé si `class(holder) ≥ required`. Sinon Miso change d'agent, avec la note « switch : la tâche demande frontier ». Le coût est estimé en caractères de handoff et en contexte utilisé (`AgentSession.ctx`) et affiché dans `/why` | `commands.rs:111-131`, `main.rs:580` |

### D. Santé des agents et bascule

| # | Tâche | Détail |
|---|---|---|
| D1 | `health.rs` : `Cooldown { agent, until, reason }` persisté dans `state_dir/health.json` | Rate limit : jusqu'au reset connu, sinon 15 min. Auth : jusqu'à ce que `miso doctor` réussisse. Crash : 3 crashs en 10 min donnent 5 min de pause. Timeout : 2 min |
| D2 | Classer les échecs à partir de stderr, des événements (`RateLimits`, `Result{ok:false}`) et des codes de sortie | `supervisor.rs`, `adapters/*` |
| D3 | Les agents en pause sont exclus de l'admissibilité, comme `min_remaining_pct`, avec la raison dans `miso route` et `/why` | `main.rs` (après A6) |
| D4 🔒 | **Bascule** : si la passe Main échoue (rate limit, crash, auth) et que `changed(snap)` est vide, Miso relance le même tour sur le candidat suivant avec le handoff. Si des fichiers ont été modifiés, il demande d'abord (« annuler et relancer sur X ? »). Une bascule au maximum par passe | `turn.rs` (finish) |
| D5 | Pour les rôles judge et critic : un relecteur indisponible est remplacé ; s'il n'en reste aucun, la revue est sautée avec une note, sans échec du tour | `fusion/roles.rs` |

### E. Infrastructure de revue (verdicts et passes read-only vérifiées)

| # | Tâche | Détail |
|---|---|---|
| E1 | `verdict.rs` : extrait le dernier bloc JSON (avec ou sans balises de code), tolère les champs manquants, `severity ∈ {critical, high, medium, low, nit}`. S'il ne parse pas, renvoie `Verdict::Unknown(text)`, qui n'escalade jamais et affiche le texte | 25 tests (JSON propre, JSON entouré de prose, tronqué, mauvais types) |
| E2 | Gabarits dans `prompts.rs` | **Judge** : tâche d'origine, diff de la passe (≤ `review_diff_chars`, sinon `--stat` et « lis les fichiers »), consigne « ne modifie rien ; juge correction, régressions, tests ; renvoie le JSON ». **Critic** : idem, centré sur les défauts, sans style. **Revise** : issues fusionnées, « corrige celles qui sont valides, justifie en une ligne celles que tu rejettes ». **Escalate** : tâche, diff du brouillon, issues ; s'il y a reject, le brouillon a été annulé |
| E3 🔒 | **Read-only vérifié** : passes de revue en permission `read` stricte (claude `--permission-mode plan`, codex `read-only`, agy `--mode=plan`). Snapshot avant et après : si `changed()` n'est pas vide, `restore`, verdict marqué ⚠ « le relecteur a écrit, modifications annulées », et une pénalité dans les stats | `turn.rs`, `snapshot.rs` |
| E4 | Les passes de revue sont `aside` : session neuve, jamais `holder()`, jamais de contexte de conversation au-delà de la tâche et du diff (économie, et pas de pollution de session) | `panels.rs:391` |
| E5 | `/review` passe sur cette infrastructure : critics des autres familles, en parallèle si possible, verdict structuré affiché ; `/review fix` enchaîne une passe Revise ; ACP inclus dans les candidats. Un refus explicite remplace le repli silencieux sur l'auteur | `commands.rs:647` |

### F. Cascade (niveau High)

| # | Tâche |
|---|---|
| F1 | `fusion/roles.rs` : `judge` = profil `balanced` ou mieux, **d'un autre agent** que le main, `roles` contenant judge, sain, avec le meilleur quota. `escalate` = class strictement supérieure, n'importe quel agent ; préfère l'agent du main si un profil plus fort existe (session conservée, pas de handoff) |
| F2 | `orchestrator.rs` : machine à états pure `Step = Launch(PassSpec) \| Restore(snap) \| Done(Outcome)`, alimentée par `on_pass_end(PassResult)`. Plafonnée par `max_passes` et `review_rounds`. Tests exhaustifs des transitions sans I/O |
| F3 | Branchement dans le chat : `Reply.passes: Vec<PassInfo { role, decision, state, usage, elapsed, verdict, snap, snap_end }>`. La passe Main reste `reply` pour la compatibilité avec le stockage (serde par défaut). `finish()` consulte l'orchestrateur au lieu de terminer |
| F4 🔒 | `reject` : `restore_turn(draft_start, draft_end, all=false)`, qui garde les modifications humaines, puis lance Escalate. `/undo` d'un tour en cascade annule de `snap` (début de la première passe) à `snap_end` (fin de la dernière passe) |
| F5 | Esc interrompt la passe en cours **et** annule la suite de la chaîne ; un message envoyé pendant une revue est mis en file d'attente (pas de pilotage d'un relecteur) |
| F6 | Après une escalade, le profil escalate devient le holder si son agent diffère. Ce changement d'agent est explicite dans les notes |

### G. Critique (niveaux High et Max)

| # | Tâche |
|---|---|
| G1 | `roles.rs` : critics = le meilleur profil de chacune des familles **autres** que le main (≤ `critics`), sain, avec du quota ; s'il en manque, la même famille avec un autre modèle, accompagnée d'une note |
| G2 | V1 séquentielle : les critics passent l'un après l'autre (réutilise F2 et F3) |
| G3 🔒 | V2 parallèle : `Phase::Fanout(Vec<Job>)` ; `Msg::Out` porte déjà `gen` : ajouter un `pass_id`. Les critics étant en read-only vérifié, la concurrence ne touche pas l'arbre ; un seul snapshot avant et après le fan-out. Annulation : tuer tous les groupes de processus |
| G4 | Fusion des verdicts : dédoublonnage par (fichier, ligne ±3, similarité du message), sévérité max, attribution « signalé par claude, agy » |
| G5 | Revise : session du main reprise ; s'il n'y a que des issues `nit` ou `low`, la révision est sautée (le tour est accepté avec les remarques affichées) |
| G6 | Max, pour un tour sans écriture avec `risk` élevé : critique de la **réponse texte** (sans diff), révision en texte |

### H. Transparence et UI

| # | Tâche |
|---|---|
| H1 | En-tête de tour : `◆ fusion·high · cascade · codex-mini → judge claude-sonnet ✓ accept` ; pendant l'exécution, une ligne de progression « judge claude-sonnet… 12 s » |
| H2 | Passes secondaires repliées sous la réponse (une ligne par passe : rôle, profil, verdict, nombre d'issues, coût) ; `Ctrl-E` les déplie |
| H3 | `/why` : niveau, signaux, besoin en class, plan, raison de chaque rôle, coût de changement d'agent, verdicts complets, coût et durée par passe, pauses appliquées |
| H4 | `miso route --tier high "<prompt>"` affiche le plan prévu (pattern et rôles) sans rien lancer |
| H5 | Notifications desktop (OSC 777, avec `notify-send` en secours) à la fin d'un tour multi-passes ou sur une demande d'approbation ; `chat.notify = true` |
| H6 | Dashboard : panneau « Fusion » avec la répartition des patterns, le taux d'acceptation des juges, les escalades et le coût moyen par pattern |

### I. Apprentissage local

| # | Tâche |
|---|---|
| I1 | Enregistrements : `Task.tier`, `Task.pattern`, `RunRecord.role` et `RunRecord.verdict` (serde par défaut, le `tasks.json` existant reste lisible) ; `Task.signals.kind` |
| I2 | Signaux implicites : `/undo` dans les 2 tours qui suivent = négatif ; changement de profil manuel juste après = négatif pour le profil routé ; relecteur qui écrit = négatif |
| I3 | `miso stats [--days N] [--json]` : par profil (succès, durée, coût, undo), par pattern (acceptation, escalade, coût en plus), par kind |
| I4 | Gating adaptatif (`learn = true`) : sur une fenêtre glissante de 30 jours avec au moins 10 échantillons, acceptation du juge > 90 % pour (kind, class du main) → passer en Single ; taux d'échec d'un profil > 30 % → pénalité de rang. Toujours montré dans `/why` (« revue sautée : 94 % d'acceptation sur 17 essais ») |
| I5 | `miso stats --reset` ; les données restent en local, aucune télémétrie réseau |

### J. Headless et CI

| # | Tâche |
|---|---|
| J1 | `miso run --tier high` : même orchestrateur, piloté par le supervisor (passes séquentielles, critics en parallèle via des threads) |
| J2 | `--output-format json` : `{plan, passes[{role, profile, status, verdict, usage}], final_text, changed_files}` ; `--usage-output-file` |
| J3 | Code de sortie : 0 accepté, 3 issues `critical` non résolues, 1 échec ; c'est utile en CI |

### K. Documentation et finitions

- Mettre à jour `config.example.toml` (section `[routing]`, `class`, `roles`), le README (Features et Commands) et le CHANGELOG (avec la ligne de migration vers eco).
- Mettre à jour `smart-agent-router-urd-v0-cli.md`, qui exclut encore la revue, l'apprentissage et l'orchestration.
- Renommer les restes de `sr` (`refs/sr/`, `.sr`), avec une migration qui lit encore les anciennes refs.

---

## 5. Ordre, dépendances et estimation

```
A ──► B ──► C ──► D ──► E ──► F ──► G(V1) ──► H ──► I ──► J ──► K
                         └──────────► G(V2, parallèle) après F stable
```

| Jalon | Lots | Ce qui devient possible |
|---|---|---|
| M1 « eco derrière une commande » | A, B | `/eco`, `/tier` ; eco garanti identique par les golden tests |
| M2 « Standard intelligent » | C, D | Routage par capacité, sélection avec historique, bascule |
| M3 « Fusion High » | E, F, G1-G2, H1-H3 | Cascade et critique séquentielle, `/review` structuré, undo d'une chaîne |
| M4 « Fusion Max et apprentissage » | G3-G6, H4-H6, I | Critique parallèle, gating adaptatif, `miso stats` |
| M5 « CI » | J, K | `miso run --tier`, sortie JSON |

## 6. Risques et garde-fous

| Risque | Garde-fou |
|---|---|
| Explosion du coût ou du quota | Déclencheurs, `max_passes`, relecteurs en aside avec diff seulement, saut si nit uniquement, gating adaptatif, revue sautée si le quota du relecteur est sous `avoid_below_pct` |
| Latence | Standard reste Single ; critique en parallèle ; ligne de progression ; Esc annule la chaîne |
| Faux positifs des juges | Escalade seulement sur `revise`/`reject` avec au moins une issue ≥ high ; `Unknown` n'escalade jamais ; les stats révèlent les juges trop sévères |
| Un relecteur qui écrit | Mode plan natif, plus vérification par snapshot, annulation et pénalité (E3) |
| Perte de modifications humaines | Snapshot de fin synchrone (A4), `/redo` qui tient compte de la dérive (A5), `restore_turn(all=false)` partout dans l'orchestrateur ; `reviewer` sur chaque lot 🔒 |
| Régression du mode eco | Golden tests B6 dans la CI |
| Quota épuisé en pleine chaîne | D5 : relecteur remplacé ou revue sautée, sans échec du tour |

## 7. Stratégie de test

- **Unitaires (purs)** : signals (tables), policy (niveau × signaux × candidats → plan), roles, verdict, orchestrator (toutes les transitions, plafonds, annulation).
- **Intégration** : faux CLIs dans `tests/fixtures/` (scripts qui émettent du stream-json et écrivent ou non des fichiers dans un repo temporaire).
  - Cascade acceptée.
  - Cascade avec escalade (`revise`).
  - Cascade rejetée, avec annulation qui conserve une modification humaine.
  - Critic qui écrit : modifications annulées et signalées.
  - Bascule sur rate limit.
  - Critique parallèle annulée par Esc.
- **Parité** : B6 (eco).
- **Manuel** : `miso route --tier max` sur 10 prompts réels, puis une session réelle `fusion·high` sur ce repo.

## 8. Exécution (routage des agents)

- Lots A1-A3, A6-A8, B, C1-C4, D1-D3, E1-E2, H, I, J et K : `worker` (Sonnet), sur ce brief, un commit par tâche, avec les vérifications ci-dessus.
- Conception de `policy.rs`, `orchestrator.rs` et de l'intégration F3/G3 : thread principal (Opus).
- Lots 🔒 (A4, A5, D4, E3, F4, G3) : `worker` implémente, puis `reviewer` (Opus) relit avant de terminer.
- Mises à jour de documentation mécaniques : `chore` (Haiku).
