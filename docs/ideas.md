# Boîte à idées

Des idées notées pour plus tard, ni planifiées ni décidées. Avant d'en implémenter une, vérifier avec `miso stats` qu'elle répond à un vrai besoin.

## PRIORITÉ : reproduire Copilot Fusion (article GitHub du 2026-12-07)

Objectif : reproduire dans Miso le fonctionnement de Copilot Fusion. Sources :
- l'article « Copilot Fusion: #1 among coding agents at one-third the cost » (blog.github.com) ;
- la doc docs.github.com/en/copilot/concepts/models/copilot-fusion.

### P1. Table de décision versionnée en fichier de données
- Ce que fait Fusion : dans un niveau d'effort, le routeur note les besoins du tour, puis parcourt une table de décision ordonnée pour choisir le plan. La table est un fichier de données versionné, validé au démarrage (dimensions de capacité, seuils, patterns, modèles). Chaque décision porte le nom de la règle qui l'a produite. Au niveau Max, plus de 150 plans sont possibles.
- Pour Miso :
  - sortir les règles de `src/fusion/policy.rs` (classe requise, choix du pattern, déclencheurs) dans un fichier TOML embarqué par défaut et surchargeable (`~/.config/miso/fusion-table.toml`) ;
  - le valider au chargement, en refusant un modèle ou un pattern inconnu ;
  - afficher l'identifiant de la règle dans `/why`, `miso route` et les enregistrements, et l'agréger par règle dans `miso stats`.
- Conserver les tests de parité eco : eco ne passe pas par la table.

### P2. Repli vers un seul agent sain
- Ce que fait Fusion : avant d'émettre un plan, il vérifie chaque modèle (accès, disponibilité de l'endpoint, santé live : taux d'erreur, capacité). Si un modèle d'un plan cascade ou critique est en mauvaise santé, il se rabat sur un seul modèle sain, choisi par un ranker, au lieu d'échouer. Les modèles sautés et les replis sont journalisés et comptés.
- Pour Miso : quand un plan multi-agents n'est pas réalisable, faire un repli explicite vers le meilleur agent sain seul, et le noter (« fallback: … »). Raisons possibles : juge ou critiques en pause, quota bas, pas d'autre famille disponible. Ajouter des compteurs de sauts et de replis dans `miso stats`.

### P3. Jusqu'à 3 critiques en `max`
- Ce que fait Fusion : jusqu'à 3 critiques d'une autre famille, puis l'auteur révise.
- Pour Miso : en `max`, autoriser 3 critiques. Avec 3 familles, il faut 2 familles différentes de l'auteur, plus un modèle différent de la même famille, ou un agent ACP. Il faut alors `max_passes ≥ 5` en `max`, donc des limites par niveau.

### P4. Les quotas comme coût dans l'apprentissage
- Ce que fait Fusion : un routeur appris qui brillait hors ligne a perdu de l'engagement en ligne, parce que sa récompense ignorait l'effet sur les quotas.
- Pour Miso : dans `src/fusion/learn.rs`, pondérer la qualité (acceptation, undo, override) par la consommation de quota de chaque profil. Les données sont dans `RunRecord.usage` et les fenêtres de quota. Une économie qui épuise un abonnement doit compter comme un coût.

### Autres enseignements à garder en tête
- Les workflows gagnent sur les tâches longues et vérifiables ; sur une conversation à plusieurs tours, aucun workflow ne bat le meilleur modèle seul. Garder `single` par défaut.
- Le cache est un coût de premier ordre : un modèle racine possède la conversation, juges et critiques ne la prennent pas. Fusion a réduit les changements de racine de 52 % à 37 % des tours.
- Re-router sur les messages récents a réduit l'abandon de 10,5 %, pour +7 % de coût. C'est déjà fait dans Miso.
- Le seuil de la cascade chez Fusion : note du juge de 1 à 5, acceptation à partir de 3.

## Réduire le coût des relectures (high / max)

Contexte : une cascade fait économiser quand le petit modèle réussit et que le juge accepte. Elle coûte plus quand le brouillon est rejeté, et la critique est toujours un surcoût. Voir `docs/plans/fusion-router.md`, section 6.

### 1. Juge économe
- Imposer un effort `low` ou `medium` aux passes judge et critic.
- Consigne « travaille sur le diff, ne lis d'autres fichiers que si c'est indispensable ».
- Pourquoi : un relecteur zélé qui lit beaucoup de fichiers peut coûter autant qu'une passe d'écriture.
- Où : `src/fusion/prompts.rs` (judge, critic), choix de l'effort dans `src/fusion/roles.rs`.

### 2. Une seule critique par défaut
- `routing.critics = 1` par défaut ; deux critiques seulement au niveau `max`.
- Pourquoi : chaque critique supplémentaire ajoute une passe complète.
- Attention : `validate()` exige `max_passes >= critics + 2`.

### 3. Apprentissage inverse : sauter le brouillon
- Si le juge rejette plus de 50 % des brouillons pour un couple (type de tâche, classe du main), sur au moins 10 essais, router directement vers un profil de classe supérieure, sans cascade.
- Pourquoi : un brouillon souvent rejeté coûte brouillon + juge + modèle fort, soit plus que le modèle fort seul.
- Où : `src/fusion/learn.rs` (à côté de `skip_review`), appliqué dans `route_fusion` et `plan_turn` ; noter la raison dans `/why`.

### 4. Budget de relecture par tour
- Option `routing.review_budget_tokens` : au-delà, la relecture est coupée avec une note (« relecture arrêtée : budget atteint »).
- Pourquoi : borner le pire cas, par exemple des critiques qui lisent tout le repo.
- Difficulté : l'usage n'est connu qu'en fin de passe pour certains CLIs. Il faudrait couper sur les événements `Usage` en flux, ou estimer avant de lancer une passe.
