# Bash completions for rgb (railway-gitea-bridge CLI)

_rgb() {
  local cur prev words cword
  _init_completion || return

  case $cword in
    1)
      COMPREPLY=($(compgen -W "login logout keys status open GET POST DELETE" -- "$cur"))
      ;;
    2)
      case "${words[1]}" in
        keys)
          COMPREPLY=($(compgen -W "list add remove" -- "$cur"))
          ;;
        GET)
          COMPREPLY=($(compgen -W "/api/mappings /api/repos /api/status /api/keys /api/credentials /health" -- "$cur"))
          ;;
        POST)
          COMPREPLY=($(compgen -W "/api/mappings /api/repos/<owner>/<repo>/enable /api/keys /api/reset /api/railway-token /api/grant-browser-session" -- "$cur"))
          ;;
        DELETE)
          COMPREPLY=($(compgen -W "/api/mappings/<id> /api/repos/<owner>/<repo> /api/keys/<id> /api/credentials/<id>" -- "$cur"))
          ;;
      esac
      ;;
  esac
}

complete -F _rgb rgb
