#!/bin/bash
# The container image as an operator runs it: read-only, no capabilities, its own user, no network. Uses the image forgebench-gateway:candidate.
set -uo pipefail; D="docker --context ${DOCKER_CONTEXT_NAME:-colima-fb-pyfloor}"; I=${1:-forgebench-gateway:candidate}; n=nat-REL-image-$$; v=nat-rel-state-$$; bad=0
ok() { if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; bad=1; fi; }
SAFE="--read-only --cap-drop ALL --security-opt no-new-privileges --network none --cpus 2 --memory 512m"
trap '$D rm -f $n >/dev/null 2>&1; $D volume rm $v >/dev/null 2>&1' EXIT
$D run --rm $SAFE $I --version; ok $? "prints its version"
[ "$($D image inspect -f '{{.Config.User}} {{json .Config.Entrypoint}}' $I)" = '65532:65532 ["/usr/bin/forgebench-gateway"]' ]; ok $? "runs as user 65532, without a shell in between"
$D run --rm --entrypoint /bin/sh $I -c true 2>/dev/null; [ $? = 127 ] || [ $? = 125 ] ; ok $? "has no shell"
$D volume create $v >/dev/null; $D run --rm --network none -v $v:/state --entrypoint sh busybox -c 'chmod 700 /state && chown 65532:65532 /state'
run() { $D run --rm $SAFE -v $v:/state "$@"; }
run $I keys --db /state/keys.db create --client-id reports --model chat --all-operations --no-expiry --out /state/reports.key; ok $? "makes a key"
ledger=$(run $I ledger provision --db /state/spend.db); ok $? "makes a ledger: $ledger"
policy=$(mktemp); chmod 644 $policy; cat > $policy <<J
{"version": 1, "key_db": "/state/keys.db", "budget_db": "/state/spend.db", "budget_ledger_id": "$ledger", "client_budgets": {"reports": {"daily": 500000000}}, "model_prices": {"openai": {"gpt-4o-mini": {"text": {"input_per_token": 15, "output_per_token": 60}}}}}
J
$D run --rm --network none -i -v $v:/state --entrypoint sh busybox -c 'cat > /state/policy.json; chown 0:0 /state/policy.json; chmod 644 /state/policy.json' < $policy
ENV=(-e FORGEBENCH_GATEWAY_POLICY=/state/policy.json -e 'FORGEBENCH_GATEWAY_MODELS={"chat":"openai/gpt-4o-mini"}' -e OPENAI_API_KEY=synthetic-openai)
run "${ENV[@]}" $I check; ok $? "check passes, with a policy file that belongs to root, as from a ConfigMap"
$D run -d --name $n $SAFE -v $v:/state "${ENV[@]}" $I >/dev/null; for i in $(seq 60); do s=$($D inspect -f '{{.State.Health.Status}}' $n); [ "$s" = healthy ] && break; sleep .5; done; [ "$s" = healthy ]; ok $? "the health check says $s"
$D top $n -o pid,user,args | tail -n +2; [ "$($D top $n -o pid | tail -n +2 | wc -l | tr -d ' ')" = 1 ]; ok $? "one process"
$D kill -s HUP $n >/dev/null; sleep 1; [ "$($D inspect -f '{{.State.Running}}' $n)" = true ]; ok $? "SIGHUP doesn't end it"
t=$(date +%s); $D stop -t 30 $n >/dev/null; code=$($D inspect -f '{{.State.ExitCode}}' $n); [ "$code" = 0 ] && [ $(($(date +%s) - t)) -lt 5 ]; ok $? "docker stop: exit $code after $(($(date +%s) - t)) s"
$D logs $n 2>&1 | sed 's/^/     /'
rm -f $policy; exit $bad
