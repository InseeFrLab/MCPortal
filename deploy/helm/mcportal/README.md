# MCPortal Helm chart

Deploys the [MCPortal](https://github.com/InseeFrLab/MCPortal) gateway. Requires Kubernetes
1.30 or newer and Helm 3.

## Installation

> [!IMPORTANT]
> Until the release that follows 0.1.0, **the default image does not start**: image `0.1.0`
> needs a newer glibc than its base provides. Set `image.tag` to a later image, as below. The
> chart is not published on GHCR yet either: install it from a checkout.

```yaml
# values.yaml
image:
  tag: sha-f92e203   # remove once a version later than 0.1.0 is released
registry:
  gateway:
    name: My gateway
  servers:
    - name: demo
      url: https://demo.example.org/mcp
      timeout: 45
ingress:
  enabled: true
  host: mcportal.example.org
```

```bash
# From a checkout of the repository:
helm upgrade --install mcportal deploy/helm/mcportal -f values.yaml

# Released version:
helm upgrade --install mcportal oci://ghcr.io/inseefrlab/charts/mcportal \
  --version X.Y.Z -f values.yaml
```

If you copy an existing `registry.yaml`, remove `gateway.http.allowed_hosts` or set it to the
Ingress host. The repository's `registry.yaml` only allows localhost: requests coming through
the Ingress would get a 403.

## Main values

Every value is documented in [`values.yaml`](values.yaml).

| Key | Default | Purpose |
| --- | --- | --- |
| `registry` | no server | content of `registry.yaml`, passed through as is; keys documented in [`src/config.rs`](https://github.com/InseeFrLab/MCPortal/blob/main/src/config.rs) |
| `guide` | `""` | deployment guide in Markdown, e.g. `--set-file guide=guide.md` |
| `image.tag` | the chart's `appVersion` | image version (`0.1.0` does not start, see above) |
| `replicaCount` | `2` | number of pods (the gateway is stateless) |
| `ingress.enabled`, `ingress.host` | `false`, `""` | exposes the MCP path, and only that path |
| `ingress.tls.secretName` | `<fullname>-tls` | TLS certificate |
| `terminationGracePeriodSeconds` | computed | see below |
| `podDisruptionBudget.enabled` | `false` | keeps `minAvailable` pods during node drains |
| `serviceMonitor.enabled` | `false` | scraping by the Prometheus operator |

The registry and the guide are stored in a ConfigMap: do not put secrets in them.

`gateway.http.bind` is always set to `0.0.0.0:8000`, and a non-empty `guide` replaces
`gateway.catalog.guide_path`. The chart does not validate the registry: the gateway does at
startup. With an invalid registry, the new pods do not start (the reason is in their logs). The
previous pods keep serving, but only until they restart: the ConfigMap is updated in place, so
they would then read the invalid registry too. Fix it, or run `helm rollback`, without waiting.

Two delays are computed from the largest `timeout` of the enabled servers:

- `terminationGracePeriodSeconds`: `timeout` + 15 s;
- `nginx.ingress.kubernetes.io/proxy-read-timeout` (only with `ingress.className: nginx`):
  `timeout` + 15 s. With another ingress controller, set the equivalent, and disable response
  buffering, through `ingress.annotations`.

The 15 s include the default `gateway.concurrency.acquire_timeout_seconds` (5 s). If you raise
it, set both delays explicitly.

## Upgrade

Change the values, then run the same `helm upgrade` command. A change to the registry or the
guide replaces the pods through a rolling update (`checksum/config` annotation).

## Migration from the former `deploy/kubernetes.yaml`

The Deployment's selector changes, and Helm does not adopt resources created with
`kubectl apply`. Install the chart next to the old deployment, then switch the Ingress. The
commands below use the SSP Cloud values, from a checkout; run them in the namespace of the old
deployment.

The release keeps the temporary name chosen in step 1 (`mcportal-gw` here), because Helm cannot
rename a release: use that name for every later `helm upgrade`.

1. Install the chart under another name, without its Ingress:

   ```bash
   helm install mcportal-gw deploy/helm/mcportal -f deploy/values-ssp.yaml \
     --set ingress.enabled=false
   ```

2. Check it: run the following, then connect an MCP client to `http://localhost:8000/mcp`.

   ```bash
   kubectl port-forward svc/mcportal-gw 8000:80
   ```

3. Replace the Ingress (a few seconds of downtime):

   ```bash
   kubectl delete ingress mcportal
   helm upgrade mcportal-gw deploy/helm/mcportal -f deploy/values-ssp.yaml
   ```

4. Delete the rest of the old deployment:

   ```bash
   kubectl delete deployment/mcportal service/mcportal configmap/mcportal-config
   ```
