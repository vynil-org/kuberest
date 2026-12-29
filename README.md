# Configure applications and their relationship from kubernetes
![logo](docs/kuberest_logo.png "KubeRest")
![Rust](https://img.shields.io/badge/rust-%23000000.svg?style=for-the-badge&logo=rust&logoColor=white)
![Kubernetes](https://img.shields.io/badge/kubernetes-%23326ce5.svg?style=for-the-badge&logo=kubernetes&logoColor=white)

[![Apache licensed](https://img.shields.io/badge/license-Apache-blue.svg)](./LICENSE)
[![ci](https://github.com/vynil-org/kuberest/actions/workflows/ci.yml/badge.svg)](https://github.com/vynil-org/kuberest/actions/workflows/ci.yml)
[![container image](https://img.shields.io/badge/ghcr.io-vynil--org%2Fkuberest-blue?logo=github)](
https://github.com/vynil-org/kuberest/pkgs/container/kuberest)


This repository contains a custom Kubernetes controller that can create/update/delete REST object on RESTfull api-endpoint.
The main goal is to not write a post-install Job filled with curl commands ever again for my applications deployments on Kubernetes. Inspirations come from the excellent [restapi terraform provider](https://registry.terraform.io/providers/Mastercard/restapi/latest/docs) and [Tekton](https://tekton.dev/docs/pipelines/).

## Use cases

- Configure OpenID applications in most ID-provider to provide seamless integration between applications
- Configure your own forge projects
- Configure any application that provide REST endpoints (that's a lot of them)

## Installation

(TL;DR: `kubectl apply -k github.com/vynil-org/kuberest//deploy`)

Since this is a kubernetes operator, the installations steps are:
- first the CustomResourceDefinition
- then the operator controlling the ressources

Feel free to pick any of the installtions options for both.

### CRD


#### kubectl

```sh
kubectl apply -f deploy/crd/crd.yaml
```
#### kustomize

```sh
kubectl apply -k github.com/vynil-org/kuberest//deploy/crd
```

### Operator

#### kubectl

```sh
helm template charts/kuberest | kubectl apply -f -
kubectl wait --for=condition=available deploy/kuberest --timeout=30s
```

#### kustomize

```sh
kubectl create ns kuberest
kubectl apply -k github.com/vynil-org/kuberest//deploy/operator
kubectl wait -n kuberest --for=condition=available deploy/kuberest --timeout=30s
```

#### helm

```sh
helm repo add kuberest https://vynil-org.github.io/kuberest/
kubectl create ns kuberest
helm install kuberest/kuberest kuberest --namespace kuberest
kubectl wait -n kuberest --for=condition=available deploy/kuberest --timeout=30s
```


### Tenant aware

The controller can either function per-tenant (refuse to read secrets from namespace that doesnt share the same label mostly) or behave globally. The default behaviour is to limit to current tenant, to activate, set the environement variable MULTI_TENANT to false (or tenants.enabled=false for the chart). You can also select the common label value using the variable TENANT_LABEL (or tenants.label for the chart).

### Vault

A script can read [Vault](https://developer.hashicorp.com/vault) KV v2 secrets, logged in with the [Kubernetes auth method](https://developer.hashicorp.com/vault/docs/auth/kubernetes) as a ServiceAccount of the `RestEndPoint` namespace. Nothing is stored in a Kubernetes Secret unless you put it in `outputs`.

```yaml
  init: |
    let vault = new_vault(#{ url: "https://vault.example.com", serviceAccount: "my-app", role: "my-app" });
    #{ db: vault.kv_read("secret", "my-app/db") }
  client:
    baseurl: https://my-app.example.com/api
    headers:
      Authorization: 'Bearer {{ init.db.token }}'
```

| `new_vault` option | |
|---|---|
| `url` | address of Vault, without `/v1` (required) |
| `serviceAccount` | name of a ServiceAccount of the `RestEndPoint` namespace (required) |
| `role` | role of the auth method (required) |
| `mount` | path of the auth method, `kubernetes` by default |
| `ca` | PEM certificates to trust in addition to the public ones |

It requires:
- `vault.enabled=true` in the chart (disabled by default), which lets the operator request ServiceAccount tokens;
- the ServiceAccount to opt in with the annotation `kuberest.solidite.fr/allow-token: "true"`;
- the Vault role to accept the audience `vault` (`vault.audience` in the chart), for this ServiceAccount and namespace only.

Call Vault from `init`: a failure there stops the reconcile before any request to your API, is reported in the status and retried. Anyone allowed to write a `RestEndPoint` in a namespace can use every annotated ServiceAccount of that namespace, and send what it reads to the API of their choice: annotate only the accounts made for this. Set a short `token_ttl` on the role (`10m` for instance): each reconcile logs in, and Vault keeps the tokens alive for 32 days by default. See [examples/vault/kubernetes-auth.yaml](examples/vault/kubernetes-auth.yaml).

**Deletion**: `init` runs again during the teardown, and no token can be issued in a terminating namespace, nor for a deleted ServiceAccount. The `RestEndPoint` then stays, and so does its namespace. With `client.teardown: true`, a failed `init` releases it instead: the teardown script and the remote deletes are skipped, so **the remote objects are left behind** (they are listed in a `TeardownAbandoned` log, and event unless the namespace is terminating: Kubernetes refuses it there). To delete them, remove the `RestEndPoint` before its namespace and ServiceAccount.

## Usage
Please see the [documentation](https://vynil-org.github.io/kuberest/docs/)