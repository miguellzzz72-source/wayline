# Network Dependency Intelligence

Wayline evolui de um resolvedor DNS com policy por dispositivo para uma plataforma de inteligência de dependências de rede. O diferencial não é apenas visualizar conexões — é conseguir responder perguntas operacionais com base em evidências.

## Grafo de dependências (exemplo)

```text
Developer workstation
Device: dev-01
DNS resolution
Policy + resolver + response
Database API
api.example.com
Cloud provider
External dependency
```

## Perguntas operacionais

- "O que será afetado se essa dependência falhar?"
- "Quais dispositivos e serviços começaram a apresentar problemas depois dessa mudança?"
- "Qual mudança de configuração provavelmente causou essa interrupção?"

## Como funciona

### 1. Dependency Discovery

O sistema constrói relações entre dispositivos, domínios, registros DNS, serviços e infraestrutura.

### 2. Blast Radius Analysis

Antes de uma mudança, identifica quais dispositivos e serviços podem ser afetados.

### 3. Incident Correlation

Correlaciona eventos DNS com alterações de configuração, deploys, alterações em Kubernetes e eventos de provedores externos.

### 4. Incident Replay

Permite reconstruir a sequência de acontecimentos e mostrar evidências de onde o problema começou.

### 5. Explainable Diagnosis

Produz um relatório com:

- O que mudou.
- Quando mudou.
- Quais dependências foram afetadas.
- Quais dispositivos apresentaram falhas.
- Quais evidências sustentam a hipótese de causa.
- Quais ações podem resolver o problema.

Não é uma IA inventando a causa de uma falha. É um mecanismo baseado em eventos, topologia, telemetria e evidências.

## Ressalva técnica

DNS não revela sozinho todas as dependências de uma aplicação. É necessário combinar os dados com integrações e informações declaradas pela infraestrutura, indicando também o nível de confiança das relações inferidas.

## Estado no código (0.12.0)

A primeira camada está implementada:

- `crates/wayline-graph`: o grafo, a validade temporal, o blast radius e a correlação. Não faz I/O e não roda no caminho de consulta (ADR-270).
- `GET /api/v1/investigations`: monta o grafo observado a partir do query log e dos change markers, correlaciona e devolve o relatório de seis seções.
- `GET /api/v1/graph`: devolve o grafo observado (nós e arestas com proveniência e confiança) em um instante, opcionalmente a vizinhança de um sujeito até 5 saltos.
- Ferramentas MCP `diagnose_incident` e `blast_radius`: os mesmos dados para agentes, com os escopos e a auditoria do chamador.
- GitHub Actions: `deploy/github-actions/` publica um deploy com repositório, commit, ator e URL do run, sem falhar o deploy se o Wayline estiver fora.
- Change markers de workloads Kubernetes (`workload.appeared`, `workload.changed`, `workload.gone`): o watcher compara os pods de cada workload e registra rollout, escala e remoção sem observar Deployments.
- `POST /api/v1/events/changes`: normaliza eventos externos (deploy, config, DNS, infra, rollout) em change markers, com dedupe por `id` e sujeitos opcionais `kind:name`.
- `ui/src/pages/Investigations.svelte`: a página `/investigations` pede sujeito e janela, mostra hipóteses com score, o que mudou, dependentes afetados, dispositivos com falha, evidências selecionáveis e próximos passos. O relatório exporta em JSON e Markdown para postmortem.
- `spec/14-network-dependency-intelligence.md`: os requisitos `NDI-001..NDI-010`.
- `spec/10`: `M48` acompanha o que falta (UI e mais fontes de mudança).

Exemplo:

```bash
curl -s 'http://127.0.0.1:8080/api/v1/investigations?from=-6h&subject=service:database' \
  -H "Authorization: Bearer $WAYLINE_TOKEN" | jq
```

A resposta traz `hypotheses` (com `score` e `evidence`), `report.whatChanged`, `report.firstFailureMs`, `report.affected`, `report.failing`, `report.evidence` e `report.actions`. Quando não há evidência suficiente, `report.note` diz isso em vez de inventar uma causa.

### Confiança das relações

| Proveniência | Como entra | Uso |
| --- | --- | --- |
| `declared` | Manifesto, Terraform, zona, afirmação do operador | A mais forte; aparece primeiro |
| `observed` | Consulta DNS, trace, health check | Prova de uso real |
| `inferred` | Heurística de nome ou tempo | Sempre rotulada; nunca escondida |

O grafo da API é uma projeção por requisição, limitada por `limit` e pelas constantes de `wayline-graph`. Uma instalação grande pode precisar de cache depois; isso será outro ADR, não uma mudança silenciosa neste.
