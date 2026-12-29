#!/usr/bin/env bash
# Usage: scripts/netem-p2p.sh PROFILE SEED OUTPUT_DIR -- HARNESS_ARGS...
# Never install a qdisc outside an ephemeral user + network namespace.
set -euo pipefail
if [[ $# -lt 5 || $4 != -- || ! $2 =~ ^[1-9][0-9]{0,8}$ ]]; then
  echo "Usage: $0 {local|good|normal|poor|extreme} SEED OUTPUT_DIR -- HARNESS_ARGS..." >&2
  exit 2
fi
case "$1" in
  local)   settings=(0 0 0) ;;
  good)    settings=(25 5 0) ;;
  normal)  settings=(60 15 0.5) ;;
  poor)    settings=(150 50 2) ;;
  extreme) settings=(300 100 5) ;;
  *) echo "Unknown netem profile: $1" >&2; exit 2 ;;
esac
seed=$2
out=$3
shift 4
mkdir -p "$out"
for tool in ip unshare tc node; do
  if ! command -v "$tool" >/dev/null; then
    echo "SKIP: missing $tool" | tee "$out/netem-error.txt" >&2
    exit 77
  fi
done
if [[ ! -x target/debug/sr2-p2p-harness ]]; then
  echo "Build the harness before entering the namespace" >&2; exit 2
fi
# A dummy non-loopback address lets ICE advertise a host candidate. All peers are
# in this one private namespace, so its local route traverses lo exactly once.
args=(--user --map-root-user --net --pid --fork --kill-child)
printf '%q ' target/debug/sr2-p2p-harness "$@" >"$out/harness-args.txt"
if ! unshare "${args[@]}" true 2>"$out/unshare.log"; then
  echo 'SKIP: isolated user/network namespaces unavailable' | tee "$out/netem-error.txt" >&2
  exit 77
fi
unshare "${args[@]}" bash -euo pipefail -c '
  d=$1 j=$2 loss=$3 seed=$4 out=$5
  shift 5
  ip link set lo up
  ip link add arena0 type dummy
  ip addr add 10.75.1.1/24 dev arena0
  ip link set arena0 up
  ip route get 10.75.1.1 >"$out/route.txt"
  tc qdisc add dev lo root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
  tc qdisc add dev lo parent 1:2 handle 20: netem delay "${d}ms" "${j}ms" loss "${loss}%" seed "$seed"
  tc filter add dev lo protocol ip parent 1:0 prio 1 u32 match ip protocol 17 0xff flowid 1:2
  tc filter show dev lo parent 1: >"$out/filters.txt"
  tc -j -s qdisc show dev lo >"$out/tc-before.json"
  result=0
  target/debug/sr2-p2p-harness "$@" || result=$?
  tc -j -s qdisc show dev lo >"$out/tc-after.json"
  tc -s qdisc show dev lo >"$out/tc-after.txt"
  echo "$result" >"$out/exit-code.txt"
' netem "${settings[@]}" "$seed" "$out" "$@"
# A successful peer exchange with zero matching UDP packets proves nothing.
node --input-type=module - "$out" "${settings[2]}" <<'JS'
import fs from "node:fs";
const dir=process.argv[2];
const get=name=>fs.readFileSync(dir+"/"+name, "utf8");
const branch=when=>JSON.parse(get("tc-"+when+".json")).find(q=>q.kind==="netem" && q.handle==="20:");
const before=branch("before"),after=branch("after");
const packets=after.packets-before.packets, drops=after.drops-before.drops;
const harnessExit=Number(get("exit-code.txt"));
const ok=packets>0 && (Number(process.argv[3])===0 || drops>0);
const result={settings:after.options,packets,drops,harnessExit,observed:ok};
fs.writeFileSync(dir+"/netem.json",JSON.stringify(result,null,2));
console.log("Isolated WebRTC UDP:",result);
process.exitCode=harnessExit || (ok ? 0 : 1);
JS
