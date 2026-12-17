# Strings owned by `gateway/src/rama_server/pages/admin.rs` — la page
# `/admin/models`.

admin-heading = Modèles
admin-models-routing-heading = Modèles et routage
admin-models-routing-intro = Configurez l’infrastructure des modèles, le catalogue, les modèles par défaut et le routage automatique au même endroit.
admin-models-tab-upstreams = Amonts
admin-models-tab-openrouter = OpenRouter
admin-models-tab-catalog = Catalogue de modèles
admin-models-tab-defaults = Modèles par défaut
admin-models-tab-fallbacks = Replis
admin-models-tab-routing = Routage automatique
admin-models-tab-aliases = Alias
model-alias-heading = Alias
model-alias-intro = Noms demandés par les clients, qui pointent vers un modèle sur un ou plusieurs backends. Le pool du type de requête décide quelles cibles sont éligibles.
model-alias-new = Nouvel alias
model-alias-name = Nom de l’alias
model-alias-name-placeholder = sonnet
model-alias-targets = Cibles
model-alias-backend = Backend
model-alias-model = Modèle
model-alias-sole-model = Modèle unique
model-alias-sole-model-hint = Le modèle que ce backend sert actuellement ; la liaison survit à un changement de modèle.
model-alias-add-target = Ajouter un backend
model-alias-remove-target = Retirer la cible
model-alias-save = Enregistrer l’alias
model-alias-delete = Supprimer
model-alias-edit = Modifier
model-alias-delete-confirm = Supprimer l’alias `{ $name }` ? Les requêtes portant ce nom ne seront plus routées.
model-alias-saved = Alias `{ $name }` enregistré.
model-alias-deleted = Alias `{ $name }` supprimé.
model-alias-empty = Aucun alias pour l’instant. Créez-en un pour donner aux clients un nom stable qui peut changer de backend.
model-alias-resolves = résout
model-alias-unresolved = cible non servie
model-alias-served = { $served } sur { $total } servies
model-alias-no-models = Ce backend n’annonce encore aucun modèle. Une cible « modèle unique » se liera dès qu’il en annoncera un.
model-alias-no-backends = Ajoutez un backend avant de définir un alias.
model-alias-name-required = Donnez un nom à l’alias.
model-alias-name-invalid = Un nom d’alias ne doit contenir ni espace ni caractère de contrôle.
model-alias-name-taken = `{ $name }` est un identifiant de modèle réel — une requête portant ce nom n’atteindrait jamais l’alias.
model-alias-targets-required = Un alias a besoin d’au moins un backend.
model-alias-target-missing = Choisissez un backend pour chaque cible.
model-alias-target-duplicate = Chaque backend ne peut apparaître qu’une fois par alias.

admin-col-model = Modèle

admin-not-configured = non configuré

admin-badge-ctx = CTX

admin-save-model = Enregistrer le modèle
admin-edit-model = Modifier
admin-edit-model-page-title = Modifier le modèle
admin-model-not-found = Modèle introuvable. Il n'est peut-être plus proposé par aucun backend.
admin-clear-overrides = Effacer tous les réglages
admin-cancel = Annuler

admin-toml-defaults-label = Valeurs d'échantillonnage (TOML)

# Tarifs par modèle pour la comptabilité des coûts (prix par 1 M de jetons, entrée / sortie).
admin-price-in-label = Prix ent
admin-price-out-label = Prix sor
admin-price-in-placeholder = sans tarif
admin-price-openrouter-placeholder = OpenRouter · { $price } / { $unit }
admin-price-openrouter-help = Les champs vides utilisent les tarifs OpenRouter affichés ici. Saisissez 0 pour fixer un prix à zéro.
admin-price-out-placeholder = sans tarif
admin-price-cache-label = Prix lecture du cache par 1M
admin-price-cache-placeholder = sans tarif

# Fenêtre de contexte (pilote la compaction automatique).
admin-context-window-full-label = Fenêtre de contexte (jetons)
admin-context-window-placeholder = défaut

# Modèles par défaut par fonctionnalité.
admin-defaults-heading = Modèles par défaut

# Capacités du modèle (tri-état) + modèles de repli.
admin-cap-tools = Outils

# Backend de recherche web (outil `search_web`).
admin-search-heading = Recherche web
admin-search-provider-label = Fournisseur
admin-search-provider-searxng = SearXNG (auto-hébergé)
admin-search-provider-brave = Brave Search API
admin-search-provider-tavily = Tavily Search API
admin-search-searxng-url-label = URL de base SearXNG
admin-search-searxng-url-placeholder = https://searxng.example.com
admin-search-brave-key-label = Clé d'API Brave
admin-search-brave-key-placeholder = laisser vide pour conserver la clé actuelle
admin-search-tavily-key-label = Clé d'API Tavily
admin-search-tavily-key-placeholder = laisser vide pour conserver la clé actuelle
admin-search-save = Enregistrer la recherche web
admin-search-saved = paramètres de recherche web enregistrés

# ─── SPA d'administration SvelteKit ──────────────────────────────────────────
# Le garde-fou de rôle du shell admin, le catalogue de workflows /admin/comfyui
# et les parties de l'éditeur de modèles absentes de l'ancienne page.

admin-needs-admin-role = Ces pages nécessitent des droits d’administrateur.
admin-overwrite-existing = écraser l'existant
admin-comfyui-reload = Recharger le catalogue
admin-comfyui-reloaded = Catalogue rechargé — { $count } workflow(s) chargé(s).
admin-comfyui-empty = Aucun workflow chargé — vérifiez le répertoire de contenu.
admin-comfyui-heading = Catalogue de workflows ComfyUI
admin-comfyui-page-title = ComfyUI — Catalogue de workflows
admin-comfyui-intro = Worker ComfyUI sans interface. La passerelle expose chaque workflow chargé comme outil comfyui_<id> que le modèle peut appeler. Les utilisateurs ne voient jamais ComfyUI.
admin-comfyui-not-configured = Non configuré
admin-comfyui-not-configured-help = Activez ComfyUI dans les paramètres, définissez son URL et son répertoire de workflows, puis redémarrez la passerelle.
admin-comfyui-operator-config = Configuration opérateur
admin-comfyui-worker-url = URL de base du worker
admin-comfyui-content-directory = Répertoire de contenu
admin-comfyui-timeout = Délai du workflow
admin-comfyui-poll-interval = Intervalle d’interrogation de la file
admin-comfyui-config-help = Le répertoire de contenu est géré par l’opérateur et ne fait pas partie du dépôt public. Modifiez-y les manifestes puis cliquez sur Recharger — aucun redémarrage requis.
admin-comfyui-loaded-workflows = Workflows chargés
admin-comfyui-node = nœud { $id }
admin-comfyui-parameters = Paramètres
admin-comfyui-required = requis
admin-comfyui-recent-jobs = Tâches récentes
admin-comfyui-reloaded-skipped = Catalogue rechargé — { $count } workflow(s) chargé(s), { $skipped } ignoré(s).
admin-comfyui-max-concurrent = Tâches simultanées
admin-comfyui-tab-workflows = Workflows
admin-comfyui-tab-jobs = Exécutions
admin-comfyui-jobs-page-title = ComfyUI — Exécutions
admin-comfyui-jobs-intro = Tous les workflows récemment exécutés par les modèles, du plus récent au plus ancien : ce qui a été produit, la durée et la conversation à l'origine de la demande.
admin-comfyui-jobs-window = Les { $count } exécutions les plus récentes enregistrées par la passerelle.
admin-comfyui-jobs-empty = Aucune exécution enregistrée pour l'instant.
admin-comfyui-worker-status = Worker
admin-comfyui-worker-reachable = Joignable
admin-comfyui-worker-unreachable = Injoignable
admin-comfyui-worker-checking = Vérification…
admin-comfyui-worker-queue = { $running } en cours · { $pending } en file
admin-comfyui-worker-software = ComfyUI { $version } · Python { $python } · PyTorch { $torch }
admin-comfyui-worker-vram = { $free } libres sur { $total }
admin-comfyui-search-placeholder = Rechercher workflows et paramètres
admin-comfyui-search-empty = Aucun workflow ne correspond à cette recherche.
admin-comfyui-filename-prefix = Préfixe de sortie
admin-comfyui-required-count = { $required } sur { $total } obligatoires
admin-comfyui-no-params = Ce workflow n'accepte aucun paramètre.
admin-comfyui-detail-empty = Choisissez un workflow pour voir le contrat vu par le modèle.
admin-comfyui-param-column = Paramètre
admin-comfyui-param-description-column = Description
admin-comfyui-filter-all = Toutes
admin-comfyui-filter-completed = Terminées
admin-comfyui-filter-pending = En attente
admin-comfyui-filter-failed = Échouées
admin-comfyui-stats-heading = Fiabilité par workflow
admin-comfyui-col-workflow = Workflow
admin-comfyui-col-runs = Exécutions
admin-comfyui-col-failed = Échecs
admin-comfyui-col-median = Médiane
admin-comfyui-col-status = Statut
admin-comfyui-col-duration = Durée
admin-comfyui-col-when = Démarrage
admin-comfyui-col-result = Résultat
admin-comfyui-job-open = Ouvrir la conversation
admin-comfyui-job-still-running = en cours
admin-comfyui-refresh = Actualiser
admin-clear-overrides-confirm = Supprimer toutes les surcharges enregistrées pour { $model } ?
admin-cap-no-fallback = (aucun)

admin-page-title = Modèles — AIplane

admin-no-models = Aucun modèle annoncé pour l'instant. Dès qu'un backend en amont sera accessible, il apparaîtra ici.

admin-filter-placeholder = Filtrer les modèles…

admin-filter-active = actifs

admin-filter-all = Tous

admin-filter-chat = chat

admin-filter-other = autres types

admin-filter-aliases = alias

admin-filter-inactive = inactifs

admin-filter-configured = configurés uniquement

admin-no-models-match = Aucun modèle ne correspond au filtre actuel.

admin-col-kind = Type

admin-col-price = Prix ent/sor/cache

admin-col-context = Contexte

admin-col-reasoning = Raisonnement

admin-col-configured = Configuré

admin-value-default = défaut

admin-value-na = s/o

admin-alias-inherits = hérite des réglages de la cible

admin-reasoning-auto-resolved = Auto → { $style }

admin-badge-price = PRIX

admin-badge-budget = BUDGET

admin-badge-caps = CAPS

admin-badge-toml = TOML

admin-other-price-note = L'échantillonnage, le raisonnement et le contexte ne s'appliquent pas à ce type — seuls les tarifs, pour la comptabilité des coûts.

admin-toml-placeholder-header = # Clés courantes (vLLM/OpenAI) :

admin-reasoning-style-label = Style de raisonnement

admin-reasoning-style-aria = Style de raisonnement

admin-reasoning-auto = Auto

admin-reasoning-none = aucun

admin-reasoning-qwen = Qwen (vLLM)

admin-reasoning-openai = OpenAI

admin-reasoning-glm = GLM / z.AI

admin-reasoning-anthropic = Anthropic
admin-reasoning-ollama = Ollama

admin-budget-placeholder = par défaut

admin-budget-hint = Nombre maximal de jetons de réflexion par niveau, au moins { $min }. Vide = sans limite. « off » désactive la réflexion.

admin-effort-default-option = (par défaut)

admin-effort-hint = Effort de raisonnement par niveau. Vide = valeur par défaut intégrée. « off » désactive la réflexion.

admin-saved-model = `{ $model }` enregistré — effet immédiat

admin-cleared-defaults = réglages effacés pour `{ $model }`

admin-price-label = { $cur }/{ $unit }

admin-price-unit-tokens = 1 M de tokens

admin-price-unit-images = image

admin-price-unit-characters = caractère

admin-price-unit-seconds = seconde

admin-alias-chip = alias

admin-defaults-intro = Choisissez le modèle présélectionné pour chaque fonctionnalité. Vide = le premier modèle disponible (comportement précédent).

admin-defaults-chat-label = Chat

admin-defaults-voice-label = Voix (transcription)

admin-defaults-speech-label = Voix (synthèse vocale)

admin-defaults-image-label = Génération d'images

admin-defaults-embedding-label = Embedding (RAG)

admin-defaults-first-option = Premier disponible

admin-defaults-saved = modèle par défaut défini sur `{ $model }`

admin-defaults-cleared = modèle par défaut réinitialisé

admin-capabilities-heading = Capacités

admin-cap-vision = Vision

admin-cap-structured-output = Sortie structurée

admin-cap-audio-input = Entrée audio

admin-cap-pdf-input = Entrée PDF

admin-cap-parallel-tools = Outils en parallèle

admin-cap-unknown = Inconnu

admin-cap-enabled = Activé

admin-cap-disabled = Désactivé

admin-cap-fallback-vision = Repli pour la vision


admin-search-intro = Choisissez le backend pour `search_web`. SearXNG nécessite une URL de base ; Brave et Tavily nécessitent des clés d'API chiffrées au repos. Si le quota d'un fournisseur est épuisé, un autre fournisseur configuré est essayé.

admin-search-brave-key-set = Une clé est enregistrée (chiffrée).
admin-search-brave-key-set-hint = Une clé est enregistrée (chiffrée) : { $hint }

admin-search-brave-key-unset = Aucune clé enregistrée.

admin-search-brave-key-clear = Supprimer la clé enregistrée
admin-search-tavily-key-set = Une clé Tavily est enregistrée (chiffrée).
admin-search-tavily-key-set-hint = Une clé Tavily est enregistrée (chiffrée) : { $hint }
admin-search-tavily-key-unset = Aucune clé Tavily enregistrée.
admin-search-tavily-key-clear = Supprimer la clé Tavily enregistrée
admin-search-tavily-enabled = Activer Tavily
admin-search-status-active = Actif
admin-search-status-inactive = Inactif

# Provenance de la fenêtre de contexte.
admin-context-detected = Détecté : { $window } jetons
admin-context-unreported = Ce backend ne communique pas de fenêtre de contexte pour ce modèle. Saisissez-la ici ou vérifiez sur le serveur.
admin-context-exceeds-detected = Ce backend annonce { $window } jetons. Les valeurs supérieures ne sont pas compactées : le serveur les tronque silencieusement.
auto-route-heading = Routage automatique des modèles
auto-route-description = Expose un alias de modèle standard qui choisit le meilleur modèle autorisé pour chaque requête.
auto-route-add = Ajouter une route automatique
auto-route-privacy = Le sélecteur reçoit le contenu nécessaire à la classification, même si le modèle de génération choisi est local.
auto-route-empty = Aucune route automatique n’est configurée.
auto-route-needs-selector = Ajoutez un upstream System One avant de créer une route automatique.
auto-route-needs-candidates = Ajoutez au moins deux modèles de chat distincts avant de créer une route automatique.
auto-route-open-upstreams = Ouvrir les upstreams
auto-route-candidates = Candidats
auto-route-edit = Modifier
auto-route-delete = Supprimer
auto-route-delete-confirm = Supprimer la route automatique « { $alias } » ?
auto-route-deleted = Route automatique « { $alias } » supprimée.
auto-route-saved = Route automatique « { $alias } » enregistrée.
auto-route-alias = Alias du modèle
auto-route-alias-help = Les clients utilisent cette valeur dans le champ de modèle standard.
auto-route-selector = Modèle sélecteur
auto-route-selector-help = Un modèle d’un upstream System One qui choisit une clé de candidat.
auto-route-editor-help = Commencez en mode d’observation, examinez les décisions de routage, puis activez la route lorsque sa stratégie est prête.
auto-route-objective = Objectif d’optimisation
auto-route-objective-quality = Qualité
auto-route-objective-balanced = Équilibré
auto-route-objective-cost = Coût
auto-route-rollout = Mode de déploiement
auto-route-rollout-shadow = Observation uniquement
auto-route-rollout-active = Actif
auto-route-rollout-help = Le mode d’observation enregistre les décisions mais envoie le trafic vers la cible de repli. Le mode actif applique la décision du sélecteur.
auto-route-confidence = Confiance minimale
auto-route-confidence-help = Les décisions moins fiables utilisent la cible de repli.
auto-route-timeout = Délai du sélecteur (ms)
auto-route-instructions = Instructions de routage
auto-route-instructions-help = Règles facultatives pour le sélecteur, en langage naturel. Aucune syntaxe spéciale n’est requise.
auto-route-instructions-placeholder = Exemple : préférez expert pour les analyses complexes et le code ; utilisez fast pour les demandes courtes et routinières.
auto-route-candidate-add = Ajouter un candidat
auto-route-candidates-help = Décrivez chaque modèle selon les requêtes qu’il doit traiter. Le sélecteur voit la clé et la description, pas le nom du modèle cible.
auto-route-candidate-key = Clé opaque
auto-route-candidate-target = Modèle cible ou alias statique
auto-route-candidate-description = Quand utiliser ce candidat
auto-route-candidate-description-help = Texte libre obligatoire. Décrivez les demandes que ce candidat traite le mieux ; le sélecteur voit ce texte, pas le nom du modèle cible.
auto-route-candidate-description-placeholder = Exemple : demandes courtes et routinières, où la faible latence et le coût comptent le plus.
auto-route-fallback = Cible de repli
auto-route-session-affinity = Conserver le premier modèle choisi pour la session
auto-route-session-affinity-help = Réutilise la cible effective pour le même client authentifié et la même session jusqu’à expiration de la durée.
auto-route-session-ttl = Durée d’affinité de session (secondes)
auto-route-cancel = Annuler
auto-route-save = Enregistrer la route
auto-route-saving = Enregistrement…
auto-route-decisions = Décisions de routage récentes
auto-route-result = Cible effective
auto-route-latency = Latence du sélecteur
auto-route-reason-selected = Sélectionné
auto-route-reason-shadow = Suggestion fantôme
auto-route-reason-low-confidence = Faible confiance
auto-route-reason-selector-error = Erreur du sélecteur
auto-route-reason-session-affinity = Affinité de session
auto-route-error-unavailable = Aucune cible configurée ne peut traiter cette requête actuellement. Vérifiez la disponibilité et les capacités des candidats, puis réessayez.
auto-route-error-internal = La route automatique n’a pas pu être chargée. Consultez les journaux de la passerelle et réessayez.
auto-route-error-invalid-body = La requête de route automatique est mal formée. Vérifiez les champs envoyés et réessayez.
auto-route-error-invalid-config = La configuration de la route automatique est invalide. Vérifiez les candidats, le repli, la confiance et les délais.
auto-route-error-nested = Les routes automatiques ne peuvent pas cibler d’autres routes automatiques. Choisissez des alias statiques ou des identifiants de modèle.
auto-route-error-missing-alias = L’URL de la requête ne contient pas l’alias de la route automatique.
auto-route-error-not-found = La route automatique n’existe pas. Actualisez la liste des routes et réessayez.
admin-error-unknown-groups = { $count ->
    [one] Groupe introuvable ici : { $groups }. Créez-le d’abord dans Administration → Groupes, ou choisissez dans la liste.
   *[other] Groupes introuvables ici : { $groups }. Créez-les d’abord dans Administration → Groupes, ou choisissez dans la liste.
}

admin-served-by = servi par { $pools }
admin-served-by-open = Ouvrir ce modèle sur le tableau des upstreams

backends-field-quantization = Quantification
backends-field-quantization-help = Facultatif. Utilisée si le serveur ne signale aucune quantification.
backends-model-context = Contexte de { $tokens } jetons
backends-quantization-invalid = Saisissez au maximum 48 caractères, sans caractères de contrôle.
backends-model-context-unreported = Contexte non signalé
