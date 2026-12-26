#!/usr/bin/env bash
# status.sh STATES..    a report in Markdown from the state files of quick.sh: the cases that fail, by team and state
# `owners` says which team repairs a case. A list with more than MOST names is cut.
set -u
. "$(dirname "$0")/lib.sh"
sort -- "$@" | awk -v owners="$tests/owners" -v most="${MOST:-100}" '
  BEGIN {
    while ((getline line < owners) > 0) {
      if (line ~ /^(#|$)/) continue
      team[++rules] = substr(line, 1, 1); rule[rules] = substr(line, 3)
      gsub(/\\S/, "[^ ]", rule[rules])
    }
    states = "crash exit value bad message stderr order again place unknown memory idle unused test"
    count = split(states, order, " ")
  }
  {
    suite = $2; sub(/\/.*/, "", suite)
    all[suite]++
    if (!(suite in seen)) {seen[suite] = 1; suites[++n] = suite}
    if ($1 == "ok") {good[suite]++; next}
    for (r = 1; $0 !~ rule[r]; r++);
    name = substr($0, length($1) + 2)
    key = team[r] SUBSEP $1 SUBSEP suite
    sub(/^[^\/]*\//, "", name)
    sum[team[r]]++
    if (++total[key] > most) {if (total[key] == most + 1) list[key] = list[key] " ..."; next}
    list[key] = list[key] (suite == "cli" ? "\n  - `" name "`" : " " name)
  }
  END {
    print "| Suite | Cases | Good | Different |\n|---|---|---|---|"
    for (i = 1; i <= n; i++) printf "| %s | %d | %d | %d |\n", suites[i], all[suites[i]], good[suites[i]], all[suites[i]] - good[suites[i]]
    split("A B C D E F G ?", teams, " ")
    for (t = 1; t <= 8; t++) {
      if (!sum[teams[t]]) continue
      printf "\n## Team %s: %d\n", teams[t], sum[teams[t]]
      for (s = 1; s <= count; s++) for (i = 1; i <= n; i++) {
        key = teams[t] SUBSEP order[s] SUBSEP suites[i]
        if (key in total) printf "\n- **%s**, %s, %d:%s\n", order[s], suites[i], total[key], list[key]
      }
    }
  }' | awk 'length($0) < 119 || /^  - `/ {print; next} {
    line = ""
    for (i = 1; i <= NF; i++) {
      if (length(line $i) > 116) {print line; line = " "}
      line = line (line == "" ? "" : " ") $i
    }
    print line
  }'
