#!/usr/bin/env bash
# make.sh   writes ../src/grammar.rs from nix.y. It needs bison 3.8.2, the version that Nix uses:
#           nix shell nixpkgs#bison -c ./make.sh
# make.sh --compare PARSER_Y   also checks that the tables are those of src/libexpr/parser.y of Nix
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT

tables() { "${BISON:-bison}" --no-lines -o "$work/$1.cc" --defines="$work/$1.hh" "$2"; }

# numbers FILE TABLE
numbers() { awk "/::$2\\[\\] =/ {on = 1; next} /};/ {on = 0} on" "$work/$1.cc" | tr -d '{'; }

constant() { grep -oE "$2 = -?[0-9]+" "$work/$1".{cc,hh} | head -1 | grep -oE '[-0-9]+$'; }

# table NAME TYPE BISON_TABLE COMMENT
table() {
  local list
  list=$(numbers mine "$3")
  echo "/// $4"
  echo "pub const $1: [$2; $(tr -cd , <<< "$list," | wc -c)] = [$list];"
}

tables mine nix.y
if [ "${1:-}" = --compare ]; then
  tables nix "$2"
  for name in yypact_ yydefact_ yypgoto_ yydefgoto_ yytable_ yycheck_ yyr1_ yyr2_; do
    cmp <(numbers mine $name) <(numbers nix $name) || { echo "make.sh: $name is not that of Nix" >&2; exit 1; }
  done
fi

{
  echo "//! The tables of the parser of Nix. ../grammar/make.sh writes this file from ../grammar/nix.y."
  echo
  echo "use crate::exact::Rule::{self, *};"
  echo
  echo "/// The number of tokens. The numbers of the other symbols follow."
  echo "pub const TOKENS: usize = $(constant mine YYNTOKENS);"
  echo "pub const FINAL_STATE: u8 = $(constant mine yyfinal_);"
  echo "/// In \`ROWS\`: the state has only its default action."
  echo "pub const NO_ROW: i16 = $(constant mine yypact_ninf_);"
  echo "/// In \`ACTIONS\`: the token is an error."
  echo "pub const NO_ACTION: i16 = $(constant mine yytable_ninf_);"
  echo
  table ROWS i16 yypact_ "By state: where its row starts in \`ACTIONS\`. The index of a token is relative to it."
  table DEFAULTS u8 yydefact_ "By state: the rule to use if the row has nothing for a token, or 0 for an error."
  table ACTIONS i16 yytable_ "A state to go to, or a negative rule."
  table CHECKS i16 yycheck_ "The token or the state that an entry of \`ACTIONS\` belongs to."
  table GOTO_ROWS i16 yypgoto_ "By symbol, after the tokens: where its row starts in \`ACTIONS\`. The index of a state is relative to it."
  table GOTO_DEFAULTS u8 yydefgoto_ "By symbol, after the tokens: the next state if the row has none."
  table RESULTS u8 yyr1_ "By rule: the symbol that it makes."
  table LENGTHS u8 yyr2_ "By rule: the number of its symbols."
  echo "/// By rule: what it does. The numbers of bison start at 2."
  awk 'BEGIN {n = 2} /^  case [0-9]+: \/\// {on = 1; next} on && /\{ [A-Za-z]+ \}/ {gsub(/[{} ]/, ""); list = list $0 ", "; n++; on = 0}
       END {printf "pub const RULES: [Rule; %d] = [Never, Never, %s];\n", n, list}' "$work/mine.cc"
  echo "/// By token: its name in a message."
  names=$(sed -n '/yy_sname\[\] =/,/YY_NULLPTR/p' "$work/mine.cc" | tr -d '\n' | sed 's/^[^{]*{//; s/"[$]accept.*//')
  echo "pub const NAMES: [&str; TOKENS] = [$names];"
} > "$work/grammar.rs"
rustfmt --edition 2024 --config-path ../../../rustfmt.toml "$work/grammar.rs"
cp "$work/grammar.rs" ../src/grammar.rs
