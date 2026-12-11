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
