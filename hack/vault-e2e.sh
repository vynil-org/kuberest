#!/usr/bin/env bash
# Start a Vault in dev mode next to a local test cluster and set up what the ignored test
# `vault::tests::integration_vault_kubernetes_auth` expects. Never run it on a real cluster:
# it uses the current kubectl context.
#
# Usage: hack/vault-e2e.sh <container network> <API server URL as seen from that network>
#   k3d cluster named "kube": hack/vault-e2e.sh k3d-kube https://k3d-kube-server-0:6443
#   then: VAULT_ADDR=http://127.0.0.1:8200 cargo test --lib -- --ignored integration_vault
set -euo pipefail

network=$1
apiserver=$2
engine=${CONTAINER_ENGINE:-docker}
ns=vault-e2e

"$engine" run -d --name vault-e2e --network "$network" -p 127.0.0.1:8200:8200 \
  docker.io/hashicorp/vault:1.20 server -dev -dev-root-token-id=root -dev-listen-address=0.0.0.0:8200

vault_exec() {
  "$engine" exec -i -e VAULT_ADDR=http://127.0.0.1:8200 -e VAULT_TOKEN=root vault-e2e vault "$@"
}
for _ in $(seq 30); do
  vault_exec status >/dev/null 2>&1 && break
  sleep 1
done

kubectl create namespace "$ns"
kubectl -n "$ns" create serviceaccount app
kubectl -n "$ns" annotate serviceaccount app kuberest.solidite.fr/allow-token=true
kubectl -n "$ns" create serviceaccount not-annotated
kubectl -n "$ns" create serviceaccount reviewer
kubectl create clusterrolebinding vault-e2e-reviewer --clusterrole=system:auth-delegator \
  --serviceaccount="$ns:reviewer"

vault_exec auth enable kubernetes
vault_exec write auth/kubernetes/config \
  kubernetes_host="$apiserver" \
  token_reviewer_jwt="$(kubectl -n "$ns" create token reviewer --duration=1h)" \
  kubernetes_ca_cert="$(kubectl config view --raw --minify -o 'jsonpath={.clusters[0].cluster.certificate-authority-data}' | base64 -d)"
echo 'path "secret/data/app/*" { capabilities = ["read"] }' | vault_exec policy write app -
vault_exec write auth/kubernetes/role/app bound_service_account_names=app,not-annotated \
  bound_service_account_namespaces="$ns" audience=vault token_policies=app token_ttl=10m
vault_exec kv put secret/app/db password=s3cret
vault_exec kv put secret/other/db password=forbidden
