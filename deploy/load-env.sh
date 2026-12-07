# Sourced by the deploy scripts: reads deploy/local.env (not committed) without
# overriding variables already set in the environment.
if [ -f deploy/local.env ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in ''|'#'*) continue ;; esac
    name=${line%%=*}
    case "$name" in *[!A-Za-z0-9_]*|'') continue ;; esac
    eval "[ -n \"\${$name+x}\" ]" || export "$line"
  done < deploy/local.env
fi
