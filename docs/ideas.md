# Boîte à idées

Des idées notées pour plus tard, ni planifiées ni décidées. Avant d'en implémenter une, vérifier avec `miso stats` qu'elle répond à un vrai besoin.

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
