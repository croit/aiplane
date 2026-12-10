# Strings owned by `gateway/src/rama_server/pages/mod.rs` — the app
# sidebar, authed page shell, login page, and the generic
# error/forbidden pages. Lives in session-core's locales/ alongside
# chrome.ftl per the shared-translation-source architecture (both
# binaries render the same chrome).

nav-brand = AIplane
user-settings-heading = My settings
nav-memory = Memory
nav-scheduled = Scheduled
nav-webhooks = Webhooks
nav-agents = Agents
nav-integrations = Integrations
nav-tools = Tools
nav-usage = Usage
nav-users = Users
nav-admin-tokens = API tokens
nav-groups = Groups
nav-models = Models & routing
nav-rag = RAG
nav-skills = Skills
nav-connectors = Connectors
nav-limits = Limits

nav-group-workspace = Workspace
nav-group-account = Account
nav-group-admin = Admin
nav-group-toggle-aria = Toggle { $label } section

nav-conversations-label = Conversations
nav-new-chat = New Chat
nav-new-conversation-aria = Start a new conversation
nav-new-conversation-title = New conversation
nav-untitled-chat = Untitled chat
nav-pin-conversation = Pin conversation
nav-unpin-conversation = Unpin conversation
nav-delete-conversation = Delete conversation
nav-search-placeholder = Search…
nav-search-aria = Search

nav-sign-out = Sign out

nav-settings = Settings

# The SPA shell's own chrome: the mobile drawer and the theme toggle,
# which the server-rendered shell had no equivalent of.
nav-comfyui = ComfyUI
nav-close-menu = Close menu
nav-open-menu = Open menu
nav-main-aria = Main navigation
nav-search-close-aria = Close search

# A failed sign-out. Silence here would show a signed-out shell over a
# live session, which on a shared machine is the worst outcome.
nav-sign-out-failed = Signing out failed, so you are still signed in: { $error }

nav-flow-error-title = Connection failed — AIplane
nav-flow-error-heading = That connection did not complete
nav-flow-error-back = Back to the app

# A failed OIDC sign-in round-trip (`/auth/login`, `/auth/callback`), shown
# to a browser; the gateway's technical reason is printed beneath it.
nav-sign-in-error-title = Sign-in failed — AIplane
nav-sign-in-error-heading = Sign-in did not complete
nav-sign-in-error-restart = Start the sign-in again
nav-sign-in-error-missing = This address is where the identity provider sends you back after a sign-in. It was opened without a sign-in result, so there is nothing to complete.
nav-sign-in-error-provider = The identity provider refused the sign-in.
nav-sign-in-error-stale = This sign-in was started in another browser, has expired or was already used.
nav-sign-in-error-failed = The gateway could not complete the sign-in.
nav-admin-required = Admin role required
nav-source-title = Source code (AGPL-3.0)
nav-source-line = AGPL-3.0 · { $version }
login-heading = Sign in to AIplane
login-description = Authenticate with your company's OIDC provider to mint API tokens and route LLM requests.
login-continue-button = Continue with OIDC →
login-source-link = Source code · AGPL-3.0
login-page-title = Sign in — AIplane
page-title-branded = { $title } — AIplane

admin-access-heading = Access & limits

nav-documentation = Docs
nav-classification = Classification
