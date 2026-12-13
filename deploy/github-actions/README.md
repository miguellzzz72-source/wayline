# GitHub Actions → Wayline

A composite action that posts one normalized change event to `POST /api/v1/events/changes`. Wayline writes it as a change marker, so a deploy can be correlated with the devices that started failing after it in `GET /api/v1/investigations` (the MCP tool `diagnose_incident`).

## Setup

1. Make an API token in Wayline with the operator role. An agent token with `ops:annotate` also works. Store it as the repository secret `WAYLINE_TOKEN`.
2. Store the base URL as `WAYLINE_URL`, for example `https://wayline.example.com`.
3. Add the step to the workflow that deploys:

```yaml
name: deploy
on:
  push:
    branches: [main]

jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4

      - name: Deploy
        run: ./deploy.sh

      - name: Tell Wayline
        if: always()
        uses: miguellzzz72-source/wayline/deploy/github-actions@main
        with:
          wayline-url: ${{ secrets.WAYLINE_URL }}
          wayline-token: ${{ secrets.WAYLINE_TOKEN }}
          kind: deploy
          subject: service:api
          summary: deploy api ${{ github.sha }}
```

Several subjects go in one comma-separated input:

```yaml
          subject: service:api, workload:prod/deploy/api, domain:api.example.com
```

The action is best effort: if Wayline can't be reached, it emits a warning and the deploy still succeeds. A repeated run is accepted once (the id is `github:<owner/repo>:run:<run id>`), so retrying a job never writes the same change twice.

## What is sent

| Field | Value |
|---|---|
| `id` | `github:<owner/repo>:run:<run id>` |
| `dedupeKey` | the same id |
| `kind` | the `kind` input (`deploy` by default) |
| `summary` | the `summary` input, or `deploy <owner/repo>@<short sha>` |
| `source` | `github` |
| `actor` | the GitHub actor |
| `url` | the `event-url` input, or the run's page |
| `subjects` | the comma-separated `subject` input, trimmed; empty by default |

The token is sent only over the URL's scheme. Use `https://` outside localhost. The action never prints the token.
