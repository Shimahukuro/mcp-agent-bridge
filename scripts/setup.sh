#!/bin/bash
# Public setup commands. Bash 3.2 is included in macOS.
set -euo pipefail
umask 077

usage() {
  cat <<'USAGE'
使い方:
  setup.sh preflight [--codex FILE] [--node FILE]
  setup.sh preflight --mock
  setup.sh install --dest DIRECTORY [--binary FILE]
  setup.sh check-codex --config FILE [--codex FILE] [--node FILE]
  setup.sh generate-schema --config FILE
  setup.sh generate-config --config FILE [--check | --update]
  setup.sh auth --config FILE [--status | --login | --repair-permissions]
  setup.sh setup-mock --dest DIRECTORY [--binary FILE]

preflight はビルド前に導入要件を確認します。--mock では Codex CLI と Node.js を確認しません。
通常利用の preflight は PATH を使います。別の実ファイルは --codex と --node で指定できます。
install / setup-mock はビルド済みの実行ファイルと設定例を配置します。
--binary の既定はソースのルートの target/release/mcp-agent-bridge です。
check-codex は現在の設定または PATH から起動経路を調べ、設定に記入する値を表示します。
generate-config は初回生成、--check は保存済みの確認、--update は差分の更新です。
生成・更新の前に MCP クライアントから Bridge を停止してください。
auth の既定は --status です。--repair-permissions は専用 auth.json の権限だけを修正します。
パスに空白がある場合は引用符で囲んでください。
USAGE
}

die() { printf 'setup: %s\n' "$*" >&2; exit 1; }
bad_args() { printf 'setup: %s\n' "$*" >&2; usage >&2; exit 2; }

from_terminal() {
  case "$1" in
    /*|'') printf '%s' "$1";;
    *) printf '%s/%s' "$PWD" "$1";;
  esac
}

codex_version_number() {
  if [[ "$1" =~ ^[[:space:]]*codex-cli\ ([A-Za-z0-9.+-]{1,64})[[:space:]]*$ ]] &&
    [[ "${BASH_REMATCH[1]}" == *[0-9]* ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
  else
    return 1
  fi
}

preflight_problem() {
  printf '要対応  %s\n' "$*" >&2
  failed=1
}

preflight_rust_tool() {
  local tool=$1 entry=$2 manager
  [[ -n "$entry" ]] || return 1
  # Rustup's usual proxies are symlinks or hard links to the rustup executable.
  manager="${entry%/*}/rustup"
  if [[ ! "$entry" -ef "$manager" ]]; then
    manager=$3
  fi
  if [[ -n "$manager" && "$entry" -ef "$manager" ]]; then
    ( cd "$source_root" && RUSTUP_AUTO_INSTALL=0 "$manager" which "$tool" )
  else
    printf '%s\n' "$entry"
  fi
}

preflight_launch_file() {
  local path=$1 directory target
  local hops=0
  # Resolve the launcher itself as well as symlinked parent directories so
  # Node receives the real filename, including the module's extension.
  while [[ -L "$path" ]]; do
    [[ $hops -lt 40 ]] || return 1
    hops=$((hops + 1))
    target="$(/usr/bin/readlink "$path")" || return 1
    case "$target" in
      /*) path=$target;;
      *) path="${path%/*}/$target";;
    esac
  done
  [[ -f "$path" && -r "$path" ]] || return 1
  directory="$(cd -P -- "${path%/*}/" && pwd -P)" || return 1
  printf '%s/%s\n' "${directory%/}" "${path##*/}"
}

preflight_cli() {
  local cli=$1 node_program=$2 kind first= output detected
  local -a launch
  if [[ -z "$cli" ]]; then
    preflight_problem 'Codex CLI が PATH にありません。CLI を導入して PATH を設定するか、--codex で実ファイルを指定してください。'
    return
  fi
  if ! cli="$(preflight_launch_file "$cli" 2>/dev/null)"; then
    preflight_problem 'Codex CLI の実ファイルを確認できません。--codex に指定したファイルやリンク先を確認してください。'
    return
  fi
  kind="$(LC_ALL=C file -bL "$cli" 2>/dev/null)" || kind=
  if [[ "$kind" == *Mach-O* && "$kind" == *executable* && -x "$cli" ]]; then
    if [[ -n "$3" ]]; then
      preflight_problem 'ネイティブ版では --node の指定を外してください。'
      return
    fi
    launch=("$cli")
  else
    # Inspect a text launcher without executing shell wrappers.
    case "$kind" in
      *text*|*JavaScript*|*script*) LC_ALL=C IFS= read -r -n 256 first < "$cli" || :;;
      *) preflight_problem 'Codex CLI の形式を確認できません。Mach-O 実行ファイルまたは Node.js 用ランチャーを指定してください。'; return;;
    esac
    if [[ "$first" =~ ^\#\![[:blank:]]*(/usr/bin/env[[:blank:]]+(-S[[:blank:]]+)?node|(/[^[:space:]]*)?/node)[[:space:]]*$ ]] ||
      [[ "$first" != '#!'* && ( "$cli" == *.js || "$cli" == *.mjs || "$cli" == *.cjs ) ]]; then
      if [[ -z "$node_program" ]]; then
        preflight_problem 'npm 版 Codex CLI に必要な Node.js が PATH にありません。Node.js を導入するか、--node で実ファイルを指定してください。'
        return
      fi
      kind="$(LC_ALL=C file -bL "$node_program" 2>/dev/null)" || kind=
      if [[ "$kind" != *Mach-O* || "$kind" != *executable* || ! -f "$node_program" || ! -x "$node_program" ]] ||
        ! output="$("${version_env[@]}" "$node_program" --version 2>/dev/null)" ||
        [[ ! "$output" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.+-][A-Za-z0-9.+-]+)?$ ]]; then
        preflight_problem 'Node.js の実行または版表示を確認できません。PATH または --node で指定した Mach-O 実行ファイルを確認してください。'
        return
      fi
      printf 'OK  Node.js %s（npm 版に必要）\n' "$output"
      launch=("$node_program" "$cli")
    else
      preflight_problem 'Codex CLI の形式を確認できません。Mach-O 実行ファイルまたは Node.js 用ランチャーを指定してください。'
      return
    fi
  fi
  if output="$("${version_env[@]}" "${launch[@]}" --version 2>/dev/null)" &&
    detected="$(codex_version_number "$output")"; then
    printf 'OK  Codex CLI %s（版表示を確認）\n' "$detected"
  else
    preflight_problem 'Codex CLI を起動して版を取得できません。導入と起動経路を確認してください。'
  fi
}

preflight() (
  local failed=0 os cpu scratch canonical_scratch output rust_path cargo_path rustup_path c_path cli_path node_path
  local -a version_env
  if ! os="$(uname -s 2>/dev/null)" || [[ "$os" != Darwin ]]; then
    preflight_problem "OS は Apple Silicon の macOS が必要です（検出: ${os:-確認不能}）。"
  fi
  if ! cpu="$(uname -m 2>/dev/null)" || [[ "$cpu" != arm64 ]]; then
    preflight_problem "CPU は arm64 が必要です（検出: ${cpu:-確認不能}）。Apple Silicon 上では Rosetta を使わないターミナルで実行してください。"
  fi
  [[ "$failed" == 0 ]] || return 1
  output="$(/usr/bin/sw_vers -productVersion 2>/dev/null)" || output=
  printf 'OK  macOS %s (%s)\n' "${output:-版未取得}" "$cpu"
  printf 'OK  Bash %s\n' "$BASH_VERSION"

  # Resolve executables before leaving the caller's working directory.
  rust_path="$(from_terminal "$(type -P rustc || :)")"
  cargo_path="$(from_terminal "$(type -P cargo || :)")"
  rustup_path="$(from_terminal "$(type -P rustup || :)")"
  c_path="$(from_terminal "$(type -P cc || :)")"
  if [[ "$1" == --mock ]]; then
    printf '省略  Codex CLI / Node.js（モックモード）\n'
  else
    cli_path="$(from_terminal "${2:-$(type -P codex || :)}")"
    node_path="$(from_terminal "${3:-$(type -P node || :)}")"
  fi
  scratch="$(/usr/bin/mktemp -d "${TMPDIR:-/private/tmp}/mcp-bridge-preflight.XXXXXXXX")" ||
    die '導入前確認用の一時ディレクトリを作成できません。'
  trap '/bin/rm -rf -- "$scratch"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  canonical_scratch="$(cd -P "$scratch" && pwd -P)" || die '一時ディレクトリの実パスを確認できません。'
  scratch=$canonical_scratch
  /bin/mkdir -p "$scratch/home" "$scratch/codex" "$scratch/src"
  version_env=(/usr/bin/env -i HOME="$scratch/home" CODEX_HOME="$scratch/codex"
    TMPDIR="$scratch" PATH=/usr/bin:/bin)
  # Run --version away from the source tree and any existing Codex home.
  if [[ "$1" != --mock ]]; then
    ( cd "$scratch" || exit 1; preflight_cli "$cli_path" "$node_path" "$3"; [[ "$failed" == 0 ]] ) || failed=1
  fi
  cd "$scratch"
  export TMPDIR="$scratch"

  rust_path="$(preflight_rust_tool rustc "$rust_path" "$rustup_path" 2>/dev/null)" || rust_path=
  cargo_path="$(preflight_rust_tool cargo "$cargo_path" "$rustup_path" 2>/dev/null)" || cargo_path=
  if [[ -n "$rust_path" ]] && output="$(RUSTUP_AUTO_INSTALL=0 "$rust_path" --version 2>/dev/null)" &&
    [[ "$output" == rustc\ [0-9]* && "$output" != *$'\n'* ]]; then
    printf 'OK  %s\n' "$output"
  else
    preflight_problem 'Rust を起動して版を確認できません。ソースのルートで選択されるツールチェーンと PATH を確認してください。'
    rust_path=
  fi
  if [[ -n "$cargo_path" ]] && output="$(RUSTUP_AUTO_INSTALL=0 "$cargo_path" --version 2>/dev/null)" &&
    [[ "$output" == cargo\ [0-9]* && "$output" != *$'\n'* ]]; then
    printf 'OK  %s\n' "$output"
  else
    preflight_problem 'Cargo を起動して版を確認できません。ソースのルートで選択されるツールチェーンと PATH を確認してください。'
    cargo_path=
  fi
  if [[ -n "$rust_path" && -n "$cargo_path" ]]; then
    printf '[package]\nname = "bridge-preflight"\nversion = "0.0.0"\nedition = "2024"\n' > Cargo.toml
    printf 'fn main() {}\n' > src/main.rs
    if RUSTUP_AUTO_INSTALL=0 CARGO_HOME="$scratch/cargo" CARGO_TARGET_DIR="$scratch/target" \
      RUSTC="$rust_path" RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER= \
      "$cargo_path" check --offline >/dev/null 2>&1; then
      printf 'OK  Rust 2024 Edition（オフラインで型検査）\n'
    else
      preflight_problem 'Rust 2024 Edition の型検査に失敗しました。Rust と Cargo の対応版とツールチェーン設定を確認してください。'
    fi
  fi

  printf '#include <stdlib.h>\nint main(void) { return EXIT_SUCCESS; }\n' > check.c
  # The system cc shim can request installation if no developer directory is selected.
  if [[ -n "$c_path" ]] && xcode-select -p >/dev/null 2>&1 &&
    "$c_path" check.c -o check-c >/dev/null 2>&1 && [[ -x check-c ]]; then
    output="$("$c_path" --version 2>/dev/null)" || output=
    printf 'OK  C ツールチェーン（SDK ヘッダーの読み込みとリンク） %s\n' "${output%%$'\n'*}"
  else
    preflight_problem 'C のコンパイルとリンクを確認できません。Apple の Command Line Tools または Xcode の導入と選択を確認してください。'
  fi

  [[ "$failed" == 0 ]] || return 1
  printf '導入前確認に合格しました。次はユーザーマニュアル第2.1節のビルドを行ってください。\n'
)

if [[ "${1-}" != preflight ]]; then
  case "$(/usr/bin/uname -s)" in Darwin) ;; *) die 'macOS 用の導入支援スクリプトです。';; esac
fi

if [[ $# -eq 0 ]]; then bad_args '操作を指定してください。'; fi
case "$1" in --help|-h) usage; exit 0;; esac
operation=$1
shift
case "$operation" in
  preflight|install|check-codex|generate-schema|generate-config|auth|setup-mock) ;;
  *) bad_args '不明な操作です。';;
esac

dest= binary= config= codex= node= mode=
while [[ $# -gt 0 ]]; do
  option=$1
  shift
  case "$operation:$option" in
    *:--help|*:-h) usage; exit 0;;
    install:--dest|setup-mock:--dest) key=dest;;
    install:--binary|setup-mock:--binary) key=binary;;
    check-codex:--config|generate-schema:--config|generate-config:--config|auth:--config) key=config;;
    preflight:--codex|check-codex:--codex) key=codex;;
    preflight:--node|check-codex:--node) key=node;;
    preflight:--mock|generate-config:--check|generate-config:--update|auth:--status|auth:--login|auth:--repair-permissions)
      [[ -z "$mode" ]] || bad_args 'モードは一つだけ指定してください。'
      mode=$option
      continue
      ;;
    *) bad_args "この操作で使えない引数です: $option";;
  esac
  [[ $# -gt 0 && -n "$1" && "$1" != --* ]] || bad_args "$option に値を指定してください。"
  [[ -z "${!key}" ]] || bad_args "$option は一度だけ指定してください。"
  printf -v "$key" '%s' "$1"
  shift
done

source_root="$(cd -P "$(/usr/bin/dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
case "$operation" in
  preflight)
    if [[ "$mode" == --mock && ( -n "$codex" || -n "$node" ) ]]; then
      bad_args '--mock では --codex と --node は指定できません。'
    fi
    preflight "$mode" "$codex" "$node"
    exit $?
    ;;
  install|setup-mock) [[ -n "$dest" ]] || bad_args '--dest を指定してください。';;
  *) [[ -n "$config" ]] || bad_args '--config を指定してください。';;
esac

support="$source_root/target/release/mcp-agent-bridge-setup"
[[ -f "$support" && -x "$support" ]] || die '導入支援プログラムをビルドしてください。ユーザーマニュアル第2.1節を参照。'

staging=
transfer=
cleanup() {
  if [[ -n "$staging" ]]; then
    # The published directory is a child, moved out of this private container.
    /bin/rm -rf -- "$staging"
  fi
  if [[ -n "$transfer" ]]; then
    /bin/rm -f -- "$transfer"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

check_bridge() {
  local help
  help="$("$1" --help 2>/dev/null)" ||
    die '配置前後の --help 確認で Bridge の実行ファイルを起動できません。実行権限、macOS・CPU と実行ファイルを確認してください。運用マニュアル第7.1節を参照。'
  [[ "$help" == *--config* && "$help" == *--print-codex-config* ]] ||
    die '指定先は対応する Bridge の実行ファイルとして確認できません。'
}

place() {
  local kind=$1 template=$2 prepared
  dest="$("$support" destination "$dest")"
  if [[ -e "$dest" || -L "$dest" ]]; then
    "$support" layout "$kind" "$dest"
    check_bridge "$dest/bin/mcp-agent-bridge"
    printf '配置済みの導入先を確認しました: %s\n' "$dest"
  else
    binary=${binary:-"$source_root/target/release/mcp-agent-bridge"}
    [[ -f "$binary" && -x "$binary" ]] || die "ビルド済みの Bridge が見つかりません: $binary"
    [[ -f "$template" && -r "$template" && -s "$template" ]] || die "設定例を確認してください: $template"
    staging="$(/usr/bin/mktemp -d "$dest.setup.XXXXXXXX")" || die '一時ディレクトリを作成できません。'
    prepared="$staging/installation"
    /bin/mkdir -p "$prepared/bin" "$prepared/private/codex-home" "$prepared/private/data/logs" \
      "$prepared/workspaces/sandbox"
    if [[ "$kind" == managed ]]; then
      /bin/mkdir "$prepared/private/codex-home/host-home" "$prepared/private/codex-home/tmp"
    else
      /bin/mkdir "$prepared/workspaces/audit"
    fi
    /usr/bin/install -m 700 -- "$binary" "$prepared/bin/mcp-agent-bridge"
    /usr/bin/install -m 600 -- "$template" "$prepared/config.toml"
    check_bridge "$prepared/bin/mcp-agent-bridge"
    printf 'mcp-agent-bridge setup v1 %s\n' "$kind" > "$prepared/.bridge-setup"
    "$support" layout "$kind" "$prepared"
    "$support" publish "$prepared" "$dest"
    printf '配置しました: %s\n' "$dest"
  fi
  printf '実行ファイル: %s/bin/mcp-agent-bridge\n設定ファイル: %s/config.toml\n' "$dest" "$dest"
  if [[ "$kind" == mock ]]; then
    printf 'MCP の引数（1行につき1項目）:\n--mock\n--config\n%s/config.toml\n' "$dest"
  else
    printf '続けて check-codex で Codex CLI を確認してください。\n'
  fi
}

read_fields() {
  local count=$1 field= received=0
  shift
  fields=()
  transfer="$(/usr/bin/mktemp "${TMPDIR:-/private/tmp}/mcp-bridge-fields.XXXXXXXX")" || return 1
  # Check the producer's status before accepting even a complete record.
  "$support" "$@" > "$transfer" || return 1
  while IFS= read -r -d '' field; do
    fields+=("$field")
    received=$((received + 1))
  done < "$transfer"
  /bin/rm -f -- "$transfer" || return 1
  transfer=
  [[ -z "$field" && $received -eq $count ]]
}

load_context() {
  read_fields 7 context "$config" || die 'Bridge の設定を読み込めません。'
  config_path=${fields[0]}
  root=${fields[1]}
  codex_home=${fields[2]}
  schema=${fields[3]}
  configured_cli=${fields[4]}
  configured_node=${fields[5]}
  approved_version=${fields[6]}
}

load_route() {
  read_fields 5 "$@" || die 'Codex CLI の起動経路を確認できません。'
  program=${fields[0]}
  launcher=${fields[1]}
  cli_path=${fields[2]}
  node_path=${fields[3]}
  route_identity=${fields[4]}
}

run_codex() (
  cd "$root"
  if [[ -n "$launcher" ]]; then
    set -- "$launcher" "$@"
  fi
  exec /usr/bin/env -i HOME="$codex_home/host-home" CODEX_HOME="$codex_home" \
    TMPDIR="$codex_home/tmp" PATH=/usr/bin:/bin "$program" "$@"
)

read_version() {
  local output
  output="$(run_codex --version 2>/dev/null)" || die '専用環境で Codex CLI の版を取得できません。'
  version="$(codex_version_number "$output")" ||
    die '起動したプログラムの出力を Codex CLI の版番号として確認できません。'
}

check_codex() {
  local fallback=
  load_context
  node="$(from_terminal "$node")"
  if [[ -z "$codex" ]]; then
    if [[ "$configured_cli" == /absolute/path/to/codex ]]; then
      codex="$(type -P codex)" || die 'Codex CLI が見つかりません。--codex で実ファイルを指定してください。'
      codex="$(from_terminal "$codex")"
    else
      codex=$configured_cli
      node=${node:-"$configured_node"}
    fi
  else
    codex="$(from_terminal "$codex")"
  fi
  fallback="$(from_terminal "$(type -P node || :)")"
  load_route route "$config_path" "$codex" "$node" "$fallback"
  read_version
  printf '専用環境で Codex CLI を起動できました。\n[codex]\nexecutable = %s\n\n[codex.approval]\nversion = %s\n' \
    "$("$support" toml-string "$cli_path")" "$("$support" toml-string "$version")"
  if [[ -n "$node_path" ]]; then
    printf 'interpreter = %s\n' "$("$support" toml-string "$node_path")"
    printf 'npm 版の JavaScript ランチャーを Node.js で起動しました。\n'
  else
    printf 'ネイティブ版を起動しました。interpreter は省略してください。\n'
  fi
  printf '上の項目を %s の該当するテーブルに記入してください。\n' "$config_path"
}

generate_schema() {
  local prepared
  load_context
  load_route configured-route "$config_path"
  read_version
  [[ "$version" == "$approved_version" ]] || die 'CLI の実測版が設定と一致しません。check-codex で確認してください。'
  if [[ -e "$schema" || -L "$schema" ]]; then
    "$support" schema "$schema" check "$version" "$route_identity" ||
      die '既存のスキーマを保持しました。作り直す場合は未使用の codex.schema_directory を指定してください。'
    printf '生成済みのスキーマを確認しました: %s\n' "$schema"
  else
    staging="$(/usr/bin/mktemp -d "$schema.setup.XXXXXXXX")" || die 'スキーマ用の一時ディレクトリを作成できません。'
    prepared="$staging/schema"
    /bin/mkdir "$prepared"
    run_codex app-server generate-json-schema --experimental --out "$prepared" >/dev/null 2>&1 ||
      die 'Codex CLI がスキーマを生成できませんでした。起動経路と版を確認してください。'
    "$support" schema "$prepared" record "$version" "$route_identity"
    "$support" publish "$prepared" "$schema"
    printf 'スキーマを保存しました: %s\n' "$schema"
  fi
  printf '続けて generate-config で専用設定を確認または生成してください。\n'
}

case "$operation" in
  install) place managed "$source_root/config/config.example.toml";;
  setup-mock) place mock "$source_root/config/config.mock.example.toml";;
  check-codex) check_codex;;
  generate-schema) generate_schema;;
  generate-config)
    case "$mode" in
      --check) "$support" settings "$config" check;;
      --update) "$support" settings "$config" update;;
      *) "$support" settings "$config" create;;
    esac
    printf '次に auth --status で専用認証を確認できます。\n'
    ;;
  auth) mode=${mode:---status}; "$support" auth "$config" "${mode#--}";;
esac
