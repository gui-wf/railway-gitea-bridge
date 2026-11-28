#compdef rgb

# Zsh completions for rgb (railway-gitea-bridge CLI)

_rgb() {
  local -a commands methods get_paths post_paths delete_paths keys_cmds

  commands=(
    'login:Authenticate via browser (passkey)'
    'logout:Clear stored session'
    'keys:Manage SSH keys'
    'status:Show bridge status'
    'open:Open the dashboard in your browser, signed in'
  )

  methods=(GET POST DELETE)

  keys_cmds=(
    'list:List registered SSH keys'
    'add:Add SSH key (from file or agent)'
    'remove:Remove SSH key by ID'
  )

  get_paths=(
    '/api/mappings:List all repo mappings'
    '/api/repos:List forge repos and Railway services'
    '/api/status:Connection health and config status'
    '/api/keys:List SSH keys'
    '/api/credentials:List all credentials'
    '/health:Health check'
  )

  post_paths=(
    '/api/mappings:Create mapping manually'
    '/api/repos/<owner>/<repo>/enable:Enable auto-deploy for repo'
    '/api/keys:Add SSH key'
    '/api/reset:Reset to setup mode'
    '/api/railway-token:Upgrade Railway token'
    '/api/grant-browser-session:Mint a one-time browser-login URL'
  )

  delete_paths=(
    '/api/mappings/<id>:Delete a mapping'
    '/api/repos/<owner>/<repo>:Disable all mappings for repo'
    '/api/keys/<id>:Delete SSH key'
    '/api/credentials/<id>:Delete any credential'
  )

  case $CURRENT in
    2)
      _describe 'command' commands
      _describe 'method' methods
      ;;
    3)
      case "${words[2]}" in
        keys)   _describe 'keys command' keys_cmds ;;
        GET)    _describe 'endpoint' get_paths ;;
        POST)   _describe 'endpoint' post_paths ;;
        DELETE) _describe 'endpoint' delete_paths ;;
      esac
      ;;
    4)
      case "${words[2]}" in
        GET|POST|DELETE) _message 'JSON body (optional)' ;;
      esac
      ;;
  esac
}

_rgb "$@"
