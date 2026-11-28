# Fish completions for rgb (railway-gitea-bridge CLI)

# Disable file completions
complete -c rgb -f

# Subcommands and HTTP methods at position 1
complete -c rgb -n "not __fish_seen_subcommand_from login logout keys status open help GET POST DELETE" \
  -a "login logout keys status open GET POST DELETE"

# Keys subcommands
complete -c rgb -n "__fish_seen_subcommand_from keys; and test (count (commandline -opc)) -eq 2" \
  -a "list add remove"

# GET endpoints (raw API mode)
complete -c rgb -n "__fish_seen_subcommand_from GET; and test (count (commandline -opc)) -eq 2" \
  -a "/api/mappings /api/repos /api/status /api/keys /api/credentials /health"

# POST endpoints (raw API mode)
complete -c rgb -n "__fish_seen_subcommand_from POST; and test (count (commandline -opc)) -eq 2" \
  -a "/api/mappings /api/repos/<owner>/<repo>/enable /api/keys /api/reset /api/railway-token /api/grant-browser-session"

# DELETE endpoints (raw API mode)
complete -c rgb -n "__fish_seen_subcommand_from DELETE; and test (count (commandline -opc)) -eq 2" \
  -a "/api/mappings/<id> /api/repos/<owner>/<repo> /api/keys/<id> /api/credentials/<id>"
