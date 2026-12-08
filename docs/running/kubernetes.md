# Running on Kubernetes

The Helm chart, scaling the resolver pods, and Kubernetes workloads as devices.

Back to [running.md](../running.md).

## Kubernetes (Helm)
The chart is published with every release as an OCI artifact (k8s 1.26+, amd64 and arm64).
Use a release version, or `0.1.0-edge.<n>` builds that follow `main`. Its source is in
`deploy/helm/wayline`, and `helm install wayline deploy/helm/wayline` from a checkout works too:
```sh
helm install wayline oci://ghcr.io/miguellzzz72-source/charts/wayline --version <version> \
  -n wayline --create-namespace \
  --set service.dns.annotations."metallb\.universe\.tf/loadBalancerIPs"=192.168.1.53
kubectl -n wayline get svc wayline-dns          # EXTERNAL-IP: point clients (DHCP) here
```
**Every option** is in the chart's commented values file:
`helm show values oci://ghcr.io/miguellzzz72-source/charts/wayline --version <version> > values.yaml`
(or [`deploy/helm/wayline/values.yaml`](../../deploy/helm/wayline/values.yaml); the site's
[Helm values](https://miguellzzz72-source.github.io/wayline/helm-values.html) page lists each key
with its default). Keep only what you change in your own file and install with `-f my-values.yaml`;
the chart's schema rejects a mistyped value with its path.
- **One LoadBalancer Service, UDP and TCP 53**, with `externalTrafficPolicy: Local` so the query log and per-device rules see real client addresses (verified in CI: a query through the LoadBalancer is logged with the sender's address). `Cluster` hides clients behind node addresses, and the install notes warn about it. Use your LB's annotation for a fixed IP: MetalLB `metallb.universe.tf/loadBalancerIPs`, Cilium `io.cilium/lb-ipam-ips`, kube-vip `kube-vip.io/loadbalancerIPs`.
- **`hostNetwork: true`** answers on port 53 of the node itself (no LoadBalancer, MAC addresses visible). Binding 53 there needs root with only `NET_BIND_SERVICE` kept; on Ubuntu nodes turn off systemd-resolved's stub listener first. k3s's CoreDNS doesn't conflict.
- **The UI and API**: `service.api.type: LoadBalancer`, or `ingress.enabled` with `ingress.host` (set `[api] trusted_proxies` in `config` to your ingress's network; with `disable_local_login`, read **Break-glass sign-in** under Users and sign-in first: where the ingress hides the client address, address checks can't be trusted).
- **Configuration**: `config:` is merged after the chart's own settings (listeners, data directory, ports): upstreams, lists, groups, `[auth.oidc]`, everything in `docs/configuration.md`.
- **Secrets**: `auth.bootstrapAdmin.existingSecret` creates the first admin (keys `username` and `password` or `password-hash`); `secretMounts` mounts Secrets at `/etc/wayline-secrets/<name>` (for example an OIDC `client_secret_file`).
- **Monitoring**: `serviceMonitor.enabled`, `prometheusRule.enabled` (down, all upstreams down, SERVFAIL rate, lists whose last good copy is over 48 hours old and whose latest refresh failed, lists that have never loaded, dropped telemetry, masked client IPs, device anomalies), and `grafanaDashboard.enabled` (a ConfigMap for the Grafana sidecar).
- **`networkPolicy.enabled`** limits who may query (`dnsFrom`), reach the UI (`apiFrom`), and scrape (`metricsFrom`).
- **Encrypted DNS**: `encrypted.dot.enabled` (853), `encrypted.doh.enabled` (443, plus `encrypted.doh.http3`), and `encrypted.doq.enabled` add DoT, DoH, and DoQ to the DNS Service; the certificate comes from `encrypted.tls.secretName` or a cert-manager `Certificate` (`encrypted.tls.certManager.issuerRef` and `dnsNames`; add a wildcard for client IDs) and is reloaded when renewed. `encrypted.proxyProtocol` accepts PROXY protocol v2 on TCP, DoT, and DoH.
- **One replica or many.** `mode: allInOne` (the default) is one StatefulSet with a volume for lists, the query log, and users. **`mode: scaled`** adds resolver pods:
  ```sh
  helm install wayline deploy/helm/wayline -n wayline --set mode=scaled --set resolvers.replicas=3
  ```
  - The StatefulSet becomes the cluster's **controller**: it creates the cluster on first start, keeps the volume, and serves the UI and API.
  - Each **resolver pod** joins it automatically with a Secret the chart generates (48 random characters; with `cluster.bootstrapSecret.existingSecret`, use at least 32, or the log warns). It takes the controller's configuration and compiled lists, and ships its query log to the controller's volume.
  - Resolver pods are trusted less than the controller: they never get the cluster's signing key, can't vote or be promoted, can't step the primary down, and can't change anything on other nodes (forward configuration changes, pause blocking, or flush caches). Make those changes on the controller.
  - A resolver pod reports ready only once it has the configuration, so it never answers unfiltered. Pods come and go: one that's gone for `resolvers.ephemeralTtlSeconds` (default 600) leaves the cluster's list of nodes. The Cluster page shows them grouped by site ("k8s: 3 resolver pods").
  - The DNS Service spreads queries over the controller and every resolver pod by default. Set `service.dns.includeController: false` to send DNS exclusively to the resolver pods and keep the controller dedicated to the web UI, API, filter lists, and storage (see [Scaling in Kubernetes](#scaling-in-kubernetes)).
  - **A node outside Kubernetes** (a Pi) can join the same cluster:
    - expose the cluster port with `cluster.service.type: LoadBalancer`;
    - list that address in `cluster.advertise` (e.g. `["https://192.168.5.100:9443"]`);
    - create a token on the controller (`kubectl exec sts/wayline -- wayline cluster token create --url https://192.168.5.100:9443 -c /etc/wayline/00-chart.toml -c /etc/wayline/10-values.toml -c /etc/wayline/20-controller.toml`);
    - then run `wayline cluster join <token>` on the Pi.
  - **Staged rollouts** (off by default): `cluster.rollout.canaries: [ephemeral]` gives each change
    to the resolver pods (with the controller) first and to a node outside Kubernetes after a
    5-minute bake, pinning the cluster back if the pods start failing. See
    [Rolling a change out in stages](../running.md#rolling-a-change-out-in-stages).
  - With Argo CD (which can't keep a generated Secret stable), create the join Secret yourself and set `cluster.bootstrapSecret.existingSecret`. A changed secret applies without restarting the controller.
  - **One resolver pod on every node:** `resolvers.kind: DaemonSet` runs the resolver pods as a
    DaemonSet (one on every node that `resolvers.nodeSelector`, `resolvers.affinity` and
    `resolvers.tolerations` allow) instead of a Deployment with `resolvers.replicas` pods. See
    [Scaling in Kubernetes](#scaling-in-kubernetes).
  - `mode: scaled` with `hostNetwork: true` is refused: the controller and a resolver pod on
    one node would both bind port 53.
  - **Don't raise the replica count of a workload that shares one volume.** Every copy would
    share one node identity, `state.db`, and query log. Each Wayline process locks its data
    directory (`<data_dir>/wayline.lock`) for as long as it runs. A second process pointed at
    the same directory waits up to 10 s for it, then exits with an error naming the holder (pid,
    host or pod, and since when). The lock is released when the process exits, even after a
    crash. Use `mode: scaled` for more pods. With your own manifests, give a single-volume
    Deployment `strategy: Recreate`, or the new pod can't start until the old one stops.

### Scaling in Kubernetes
- **`allInOne` or `scaled`.** `allInOne` is one pod with one volume. It's simple, and it's
  enough for a home network: one pod answers tens of thousands of queries per second.
  `scaled` adds resolver pods for availability: a pod can restart or move while the others keep
  answering. The controller keeps the volume (users, the query log, lists) and the
  configuration. Resolver pods hold no state, so add or remove them freely
  (`resolvers.replicas`, or one on every node with `resolvers.kind: DaemonSet`, below).
- **Don't raise `replicas` on a workload with one volume.** The pods would share one node
  identity, `state.db`, and query log. The data-directory lock stops the second pod (see
  above), so use `mode: scaled` instead.
- **Each pod has its own cache and rate limits.** A new pod starts with an empty cache, so its
  hit rate is low for its first minutes. The Cluster page shows each pod's hit rate. Per-client
  rate limits apply per pod, so a client spread over three pods can send up to three times the
  limit.
- **Spread the pods.** With `externalTrafficPolicy: Local` (needed to see real client
  addresses), each Kubernetes node sends queries only to its own pods. Use
  `resolvers.affinity` (for example podAntiAffinity on `app.kubernetes.io/component: resolver`)
  to put them on different nodes, or run one on every node with `resolvers.kind: DaemonSet`
  (next). The Cluster page's **Load balance** check flags a pod that takes more than twice its
  fair share of its site's queries.
- **One resolver pod on every node (`resolvers.kind: DaemonSet`).**
  ```yaml
  mode: scaled
  resolvers:
    kind: DaemonSet          # Deployment (the default) or DaemonSet
    nodeSelector:
      topology.kubernetes.io/region: home
  service:
    dns:
      type: LoadBalancer
      externalTrafficPolicy: Local
  ```
  - **When to choose it.** When each Kubernetes node should answer the devices in front of it:
    the DNS address is announced from every node, each site has its own nodes and its own
    address, or a Service with `internalTrafficPolicy: Local` sends each node's queries to its
    own pod. A Deployment gets there only with a replica count kept equal to the node count, a
    required anti-affinity and a strategy without surge, and a new node gets no pod until you
    raise the count. With the DaemonSet a node that joins the cluster gets its resolver pod,
    and one that leaves loses it, without a values change. Stay with the Deployment when a few
    pods are enough for a cluster of many nodes. The controller accepts 30 joins a minute
    ([Joins](../running.md#clusters)), so where a DaemonSet starts more than 30 pods at once
    (an install, a kind switch, a grown node pool), the rest join over the following minutes:
    stage a large cluster with `resolvers.nodeSelector`.
  - **Which nodes.** Every node that `resolvers.nodeSelector`, `resolvers.affinity` and
    `resolvers.tolerations` allow. Control-plane nodes usually carry a taint, so they get a pod
    only with a toleration for it. `resolvers.replicas` is not used. Leave out a required
    podAntiAffinity between resolver pods: a DaemonSet runs one pod per node already, and that
    rule would leave a rollout's new pod pending on the node of the pod it replaces.
  - **The same pods.** They join the controller, take its configuration and lists, and ship
    their query log, exactly as the Deployment's pods do, and the DNS Service, the
    NetworkPolicy, the metrics Service and the alert rules select them the same way. They are
    not on the host network: they listen on `dnsPort` and the DNS Service maps port 53 to it,
    so a namespace under the `restricted` Pod Security Standard can run them.
  - **Rollouts: the new pod first.** A rollout goes one node at a time: the node's new pod
    starts and joins, then the old one stops, as with the Deployment, so every node has a
    ready resolver pod throughout. A node runs two resolver pods for a few seconds and needs
    room for both; where it has none, the new pod stays pending, the old one keeps answering,
    and the rollout waits there. A pod that is deleted or crashes still leaves its node
    without one until it's back: give devices a second DNS server (another node's address, or
    a node outside Kubernetes) if that matters.
  - **Node maintenance.** `kubectl drain --ignore-daemonsets` leaves DaemonSet pods in place
    (without the flag drain stops at them), so a drained node keeps its resolver pod and keeps
    answering until it goes down. To take a node's DNS away first, put its pod in
    [maintenance](../running.md#taking-a-node-down-for-maintenance), or label the node out of
    `resolvers.nodeSelector`.
  - **A LoadBalancer address per site with `externalTrafficPolicy: Local`.** With `Local` a
    load balancer announces the DNS Service's address only from nodes that have a ready pod of
    it, and each node answers with its own pods, so devices keep their addresses. With a pod on
    every node, every node can announce the address and answers what reaches it. For one
    address per site, add a LoadBalancer Service of your own for each site, with the selector
    of the chart's DNS Service (`kubectl get svc <release>-dns -o yaml`) and
    `externalTrafficPolicy: Local`, and have your load balancer announce it from that site's
    nodes only. The chart doesn't create those Services. With an address per site, the Cluster
    page's **Load balance** check compares pods of one cluster site, so it can flag the busiest
    site's pod although nothing is wrong, unless `resolvers.site` (below) gives each site's
    pods their own site.
  - **Changing the kind of an installed release.** Helm deletes the one object and creates the
    other in the same upgrade, and every old pod stops while the new ones start: for a moment
    (about 3 s on a three-node kind cluster, longer past 30 nodes as above) only the
    controller answers DNS — or, with `service.dns.includeController: false`, the DNS Service
    briefly has no endpoints until the new resolver pods start and join. The join Secret is
    kept, so the new pods join the same cluster. Do it when a short interruption is acceptable.
    A tool that applies the manifests without pruning (Argo CD with pruning off) leaves the old
    object next to the new one, two resolver pods per node: delete it by hand.
- **Keeping the controller off the DNS Service (`service.dns.includeController: false`).**
  By default (`true`), the DNS Service in `mode: scaled` selects both the controller and every
  resolver pod. Setting `service.dns.includeController: false` narrows the DNS Service selector
  to the resolver pods (`app.kubernetes.io/component: resolver`), so the controller stays
  dedicated to the web UI, API, filter list compiles, Kubernetes workload watches, and storage
  without taking client DNS queries. With `externalTrafficPolicy: Local`, the load balancer also
  announces the DNS address only from nodes running a ready resolver pod.
  - Has no effect in `mode: allInOne` (there is only one pod).
  - Refused when `service.dns.alsoServe.api` or `service.dns.alsoServe.cluster` is `true`: only
    the controller listens on those ports, so expose them through `service.api` / `ingress` and
    `cluster.service` instead.
  - Refused when `resolvers.kind` is `Deployment` (the default) and `resolvers.replicas` is `0`,
    because the DNS Service would have zero endpoints. Allowed with `resolvers.kind: DaemonSet`
    regardless of `resolvers.replicas`.
  - When changing `resolvers.kind` on an installed release with `includeController: false`, the
    DNS Service briefly has no endpoints while the new resolver pods start and join.
- **What one Kubernetes node protects against:** a pod crash, an upgrade, or a pod being
  rescheduled. The other pods keep answering. It doesn't protect against the node itself going
  down. For that, run pods on several nodes, or add a node outside Kubernetes (a Pi) as a
  replica that clients use as their second DNS server.
- **On the Cluster page**, the topology shows each site with its nodes and its pods grouped by
  Kubernetes node. Each line's thickness is that node's share of the queries; amber means not
  ready or behind on configuration, and red means down. Select a pod to jump to its row (pod
  name, Kubernetes node, share of queries, cache, and restarts) and its machine. The events
  count pods joining, pods gone, and restarts in the last hour.
- **One IP for DNS, the UI, and the cluster port.** Don't give the `api` or cluster Service
  the DNS Service's IP (Cilium's `lb-ipam-sharing-key`, MetalLB's `allow-shared-ip`). With
  `externalTrafficPolicy: Local`, both only share an IP between Services that select the same
  pods. In `mode: scaled` the DNS Service also selects the resolver pods, so it loses the IP
  and DNS stops on that address. Instead set `service.dns.alsoServe.api: true` (and
  `.cluster: true` for a node outside Kubernetes; requires `service.dns.includeController: true`,
  the default). The DNS Service then carries those ports
  too, but only the controller listens on them. Keep `service.api` on `ClusterIP` (it still
  serves the ingress). The install notes warn when an `api` or cluster Service is a
  LoadBalancer in scaled mode.
  - **With pods on more than one node, take care.** With `externalTrafficPolicy: Local`, the
    load balancer announces the IP from a node that has a ready pod of that Service, and that
    node delivers only to its own pods. If it's a node that runs only a resolver pod, DNS on
    port 53 keeps working but the UI and cluster ports go nowhere, and which node announces can
    change after any restart. A node outside Kubernetes that joined through that address then
    can't reach the controller.
  - **Safe setups:** a single-node cluster; the controller on every node that can announce
    the address (`affinity`); a LoadBalancer Service with its own address for the port
    (`cluster.service.type: LoadBalancer` for the cluster port, with the nodes' `--url` pointing
    at it, and `service.api.type: LoadBalancer` or an ingress for the UI); or no resolver pods
    (`resolvers.replicas: 0`, with the Deployment). With `resolvers.kind: DaemonSet` and more
    than one node, a node that runs only a resolver pod is the normal case, so use the
    LoadBalancer Service or the ingress. The install notes warn when `alsoServe` is combined
    with `externalTrafficPolicy: Local` and resolver pods.
- **The resolver pods' site: `resolvers.site`.** Every pod announces `cluster.site` (default
  `k8s`). `resolvers.site` gives the resolver pods another one, as a container's environment
  variable gives a value: `value` (a fixed site for every pod) or `valueFrom` (any `EnvVarSource`,
  read for each pod, copied into `WAYLINE_CLUSTER_SITE` as is; it wins over `value`):

  ```yaml
  resolvers:
    site:
      # each node is its own site
      valueFrom:
        fieldRef: { fieldPath: spec.nodeName }
  ```

  ```yaml
  resolvers:
    site:
      # every node of a zone shares the zone's site: a group says `nodes = ["site:<zone>"]` once,
      # and isn't edited when a node is added or replaced
      valueFrom:
        fieldRef: { fieldPath: "metadata.labels['topology.kubernetes.io/zone']" }
  ```

  The zone form needs no permission on the resolver pods: since Kubernetes 1.35 the
  `PodTopologyLabelsAdmission` admission plugin (beta, on by default) copies the node's
  `topology.kubernetes.io/zone`, `topology.kubernetes.io/region` and `kubernetes.io/hostname`
  labels onto each pod when it is scheduled; in 1.33 and 1.34 it is alpha, behind a feature gate.
  Groups with `nodes = ["site:<name>"]` then apply to the devices whose queries reach that site's
  pods: give each site its own LoadBalancer with `externalTrafficPolicy: Local`, announced from
  that site's nodes (see *Several sites on one cluster* under Groups and devices in
  [the running guide](../running.md#several-sites-on-one-cluster), which also covers groups for
  two sites that reuse one network). Only the resolver pods get it: the controller keeps
  `cluster.site`, and it is a member like the others. A pod's site decides all of these, so
  choose it knowing each effect:
  - **its groups:** the groups with `nodes` that select it;
  - **staged rollouts:** a canary `site:<name>` in `cluster.rollout.canaries` matches the pods of
    that site;
  - **reads of the cluster:** `scope=site:<name>` of the API's cluster reads, and the pods listed
    under each site on the Cluster page (in place of "k8s: 3 resolver pods");
  - **the shipped query log:** a `to` that names a site;
  - **alerts and metrics:** the `site` label of the alerts and of the cluster metrics.


  **A `valueFrom` that resolves to nothing** (a node without the label, a cluster before 1.35 or
  with the gate off, a pod bound before the plugin was on) is an empty `WAYLINE_CLUSTER_SITE`,
  which counts as unset: the pod
  takes `resolvers.site.value` when it is set, else `cluster.site`, and keeps serving with that
  site's groups. It says so in its log at start, in its health (`site_empty`, degraded: the
  health icon and the Service health page) and in `wayline_cluster_site_empty`. With
  `resolvers.site.required: true` (it needs `valueFrom`, or a `WAYLINE_CLUSTER_SITE` in
  `extraEnv`) such a pod doesn't become ready instead (`/readyz` says `site_missing`; it isn't
  restarted for it): behind `externalTrafficPolicy: Local`, a site's other ready pods keep
  serving, and no device lands in another site's groups. A new pod that never turns ready also
  holds up a rolling update (resolver pods are replaced with `maxUnavailable: 0`, with either
  `resolvers.kind`) until it gets a site or the change is rolled back; `helm upgrade --wait`
  fails at its `--timeout`. With a DaemonSet, a node without the label the site comes from
  keeps the rollout from completing while the other nodes are still updated; if that node's
  old pod was ready (the upgrade that sets `required`, or a label removed since), the nodes
  not yet updated wait behind it. Health stays degraded even when no resolver pod is ready
  (each still answers what reaches it): alert on the resolver pods' ready count (the
  Deployment's ready replicas, or the DaemonSet's `numberReady` against
  `desiredNumberScheduled`), or on `wayline_cluster_site_empty`.

  `extraEnv` still goes to the controller as well as the pods, so a site set there is the
  controller's too: use `resolvers.site` for the resolver pods alone. A
  `WAYLINE_CLUSTER_SITE` in `extraEnv` together with `resolvers.site.valueFrom` is the pods' site
  (the pod has one entry of that name).
- **Pods that shut down leave the cluster.** On SIGTERM (scaled in, replaced by a rollout,
  or deleted) a resolver pod tells the controller it's leaving, and it's dropped from the
  Cluster page at once (event **Left**). A pod that dies without shutting down (a crash, an
  out-of-memory kill, a lost node) can't say so: it shows as down and expires after
  `resolvers.ephemeralTtlSeconds`, as before. Only resolver pods leave this way; the
  controller and nodes outside Kubernetes stay members across restarts.
- **Rollouts without lost lookups.** On shutdown a pod reports not ready, then keeps answering
  for `drainDelaySeconds` (default 5; passed as `WAYLINE_DRAIN_DELAY_SECS`, which is
  `[node] drain_delay_secs`) while the Service stops
  sending it queries, and only then stops. Outside Kubernetes the default is 0.
- **Metrics.** With `serviceMonitor.enabled`, Prometheus scrapes the controller and every
  resolver pod (a headless `<release>-resolver-metrics` Service), so query, SERVFAIL, and
  latency metrics cover all the traffic, and so do the alerts and SLO rules of
  `prometheusRule.enabled` (both jobs, `<release>-metrics` and `<release>-resolver-metrics`;
  before 0.5.0 they watched only the controller). With the kube-prometheus-stack
  chart, give the rules its `release` label so Prometheus loads them
  (`prometheusRule.labels: {release: <its release name>}`). On the controller, per member:
  `wayline_cluster_peer_info{kube_node, pod}`,
  `wayline_cluster_peer_queries_per_second`, `wayline_cluster_peer_cache_hit_ratio`, and
  `wayline_cluster_peer_restarts`, per member.

### Kubernetes workloads as devices
Your cluster's pods can be devices like any laptop or TV: named by the workload that runs
them, grouped, filtered, and watched. Wayline reads each pod's owner and calls the pod's
address by its **workload**: `media/deploy/jellyfin` for the Deployment `jellyfin` in the
namespace `media`, and likewise `sts`, `ds`, `job`, `cronjob` (every run of a CronJob is one
device), and `pod` for a bare pod. A Deployment's three replicas are one device, before and
after every rollout, so its top domains, anomaly baseline, rhythm, and timeline carry on when
its pods are replaced.

A new pod often asks DNS before Kubernetes reports its address. The query log still names those
first queries by the workload. The dashboard and the anomaly engine wait up to 2 seconds for an
address they don't know yet, so a CronJob's short runs count under the CronJob. While this is on,
those numbers run up to 2 seconds behind for devices outside the cluster. A restart of
Wayline keeps all of it: each node saves its workload counts hourly and at shutdown
(`workload-counts.json` in the data directory), and the restored top lists name workloads, not
the pods' addresses.

Turn it on in the chart's values:
```yaml
kubernetes:
  enabled: true
  clusterDns: 10.43.0.10     # kubectl -n kube-system get svc kube-dns -o jsonpath='{.spec.clusterIP}'
  podCidr: 10.42.0.0/16      # optional: PTR lookups for pod and Service addresses go to CoreDNS too
  serviceCidr: 10.43.0.0/16  #   (leave both out if the nodes' own DNS includes Wayline, below)
service:
  dns:
    clusterIP: 10.43.0.53    # a fixed address inside the Service network, for the kubelet setting
```
The controller (or the `allInOne` pod) then gets a service-account token and a ClusterRole that
can only `get`, `list`, and `watch` pods and namespaces. Resolver pods get no token. The
controller sends the workload table to every node in the cluster (a Pi included, so it names
the rows it ships), and the nodes ask for it again every minute. A resolver pod that starts
(a rollout, a restart, a new node) answers queries at once but reports ready only once the
table is in (`/readyz` says `workloads_pending`, after `syncing`; it asks for the table every 2
seconds meanwhile): until then a pod's address is no workload, and its queries would land in the
group of the network or site the pod is in instead of the workload's. The table that counts is
one the controller built after its first list of the pods (of every namespace named in
`kubernetes.namespaces`, if you set it), even when that list found none: a controller that has
just started, or can't list them (its token lacks the rights, the API server is down), sends the
pods a table built from nothing, or built before the list came back, and marks it as such, and
the pods keep waiting. One namespace the token may not list is enough for that: with
`kubernetes.namespaces = ["a", "b"]` and no right to list `b`, the controller keeps marking its
table for as long as that is so, and every resolver pod waits its 30 seconds at each start and
then shows the table as missing; its own health shows the list error. A namespace added by a
reload is waited for in the same way until its first list is in. (A controller of an older version doesn't mark that table, so a resolver
pod that talks to one takes the first table for the real one, and the real one follows within
seconds, as it was before this wait existed.) After 30 seconds without a table
it turns ready anyway, says so in its log, and its health is degraded
(`kubernetes_table_missing`, which also shows on the Kubernetes line of the health
overview) until the table comes (it keeps asking meanwhile, after 5, 10, 20 and then every 30 seconds, and
every minute again once it has one), so a controller that can't send one never keeps every resolver
pod out of the Service. (A resolver pod gets the cluster's configuration
from the controller first, so with the controller down a pod stays in `syncing`, as before this
wait existed; the 30 seconds are for a controller that is up and has no table.) A new node's
resolver pod therefore has no ready endpoint in the Service for the time it waits, a few seconds
normally and up to 30, and a rollout of N pods takes N times that, one pod at a time (the chart
rolls with `maxUnavailable: 0`, so the pods that are running keep answering meanwhile). A
configuration change that turns `kubernetes.enabled` on doesn't make a ready pod unready: the
table follows within seconds. The chart also sends
`cluster.local` (and the reverse zones of `podCidr` and `serviceCidr`) on to CoreDNS, so
Service names keep working. That route is `node_only` (CLU-006): a Pi in the same cluster
doesn't get it, since it can't reach CoreDNS, and answers `cluster.local` like any other name.
Set Kubernetes options through these values, not as a `[kubernetes]` table in `config`: the
chart writes that table.

**Pods should ask Wayline directly.** If they ask CoreDNS and CoreDNS forwards to
Wayline, every query comes from CoreDNS's address, unless CoreDNS sends the pod's address
and Wayline trusts it (`[clients] trust_edns_ecs_from`, with its conditions: see
[Groups and devices](../running.md#groups-and-devices)). Two ways to ask directly:
1. **The whole cluster (recommended).** Point the kubelet's cluster DNS at Wayline's DNS
   Service first and CoreDNS second. On k3s, in `/etc/rancher/k3s/config.yaml` on every
   node, then restart k3s:
   ```yaml
   kubelet-arg:
     - "cluster-dns=10.43.0.53,10.43.0.10"   # service.dns.clusterIP, then CoreDNS
   ```
   Use `kubelet-arg`, not k3s's own `cluster-dns` option, which also moves CoreDNS's
   Service (k3s keeps its own value in the kubelet's configuration file, and the flag wins).
   Restarting k3s leaves running pods running; new pods use the setting, so restart workloads
   (`kubectl -n media rollout restart deploy`) to move the ones that are running. On kubeadm
   clusters, set `clusterDNS` in the kubelet's configuration. Wayline keeps answering
   the cluster's names through CoreDNS, so Services resolve as before. CoreDNS second keeps
   lookups working if the DNS Service has no ready pods; images based on Alpine (musl) ask
   both servers at once, so some of their lookups arrive through CoreDNS and count under it.
   To start new clusters this way, have the install script write the file before installing
   k3s (`sudo install -D -m 0600 k3s-config.yaml /etc/rancher/k3s/config.yaml`).
   Wayline's own pods keep asking CoreDNS (`kubernetes.ownPodsUseClusterDns`, on by
   default), so they never depend on their own Service.
2. **One workload at a time** (a good first step before the whole cluster). Give its pods
   their own DNS settings:
   ```yaml
   spec:
     dnsPolicy: "None"
     dnsConfig:
       nameservers: ["10.43.0.53"]
       searches: ["media.svc.cluster.local", "svc.cluster.local", "cluster.local"]
       options: [{ name: ndots, value: "5" }]
   ```
**The nodes' own DNS.** CoreDNS sends everything outside the cluster to the node's DNS
servers (its `forward . /etc/resolv.conf`), so give each node two, for example a Pi and
Wayline's LoadBalancer address. On Ubuntu with NetworkManager, add the second to the
netplan file's `nameservers.addresses`, apply it without taking the link down (`sudo netplan
generate && sudo nmcli connection reload && sudo nmcli device reapply <interface>`), then
`kubectl -n kube-system rollout restart deploy/coredns`. Once the nodes' DNS includes
Wayline, leave `kubernetes.podCidr` and `serviceCidr` out: CoreDNS passes reverse names it
doesn't know (`fallthrough in-addr.arpa`) to the node's servers, so an unknown pod address's
PTR would loop between Wayline and CoreDNS.

Traffic from a pod to a Service address keeps the pod's own address (kube-proxy and Cilium don't
rewrite it), so "Client IPs appear masked" isn't affected. With `ndots: 5` you'll see
questions like `grafana.com.media.svc.cluster.local`. They go to CoreDNS and come back
NXDOMAIN: that's how Kubernetes searches, and the traffic map shows it as it is.

**Groups.** A workload's group is the first of:
1. the label `wayline.io/group=<group>` on its pods;
2. the same label on its namespace (`kubectl label namespace media wayline.io/group=media`);
3. the first matching rule of `kubernetes.map` (`[{namespace: "media*", group: "iot"}]`, with
   optional `kind` and `name`), or one made in the UI;
4. `kubernetes.defaultGroup`;
5. otherwise its network's group, or `default`, like any device you haven't named.

A label naming a group that doesn't exist is logged once and ignored. Labels take effect within
seconds, on every node, with no configuration change. Everything a group does then applies to
the namespace: lists, quick rules, blocked services, schedules, upstreams. A `$client` rule
names a workload by its name (`||ads.example^$client=media/deploy/jellyfin`).

**In the UI**, the Clients page gets a **Workloads** tab: each workload with its kind,
namespace, group and where it came from, its pods, its queries and blocks in the last 24 hours,
and when it last asked. Click one for its day on the timeline. Everywhere a device shows, a
workload has a small cube and its name, with the pod and address on hover. "Name this device…"
is off for workloads, because Kubernetes names them. "Add to group…" previews and then saves a
rule for exactly that workload. A label is the Git way to do the same. Explain says which
workload and pod asked and where the group came from. The query log keeps each pod's own
address. Each row is named by the workload that held that address when the query was made, so
an address reused after a rollout doesn't relabel the past. Filter it by workload with
`?client=media/deploy/jellyfin`.

**API and agents.** `GET /api/v1/kubernetes/workloads` lists the workloads (filter by
`namespace` or `group`), and `GET /api/v1/kubernetes/status` says whether this node watches or
takes the table from the cluster. `PUT /api/v1/kubernetes/map/{namespace}/{kind}/{name}` with
`{"group": "iot"}` writes a rule (`*` for any kind or name). The MCP tools are `list_workloads`
and `get_workload`. `plan_assign_client` with a workload's name plans a rule. A workload's name
works as `client` in the query log, the timeline, rhythm, identity, and explain.

**When the API server can't be reached**, DNS answers as always. Pods keep the names they had,
and new pods are plain addresses until the watch is back. After 15 minutes the health level
turns **degraded** (`kubernetes_stale`), and the `WaylineKubernetesWatchStale` alert
fires. A resolver pod that went ready without the table (see above) is degraded with
`kubernetes_table_missing` until it has one. Metrics: `wayline_kubernetes_pods`, `wayline_kubernetes_workloads`,
`wayline_kubernetes_table_age_seconds`, `wayline_kubernetes_watch_errors_total`,
`wayline_kubernetes_sync_total{result}`, and `wayline_kubernetes_watching`.

Limits: one Kubernetes API per cluster; pods on the host network are the node's address and
stay that; a deleted pod's address stays its own for 30 seconds (queries still in flight), then
the history keeps who held it for 30 days; at most 20,000 pod addresses (the metric
`wayline_kubernetes_addresses_dropped` says when more are left out). Wayline doesn't answer
`cluster.local` itself: CoreDNS does.
