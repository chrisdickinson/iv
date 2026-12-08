# Mistral

iv talks to Mistral's chat completions API (La Plateforme,
`https://api.mistral.ai/v1`) with `kind "mistral"`.

## Get a key

1. Sign up at <https://console.mistral.ai> and create (or join) an
   organization/workspace.
2. Pick a plan under **Admin → Billing**:
   - **Experiment** (free): no card; verify a phone number by SMS. Limits are
     low and per model (reportedly ~1 req/s), and you opt into your data being
     used for training. Fine for trying iv out.
   - **Scale** (pay as you go): add a card or prepaid credits. Running out of
     credit returns HTTP 402.
   Exact limits for your workspace are under **Admin → Limits**.
3. Create a key at <https://console.mistral.ai/api-keys> (**Create new key**).
   It's shown once; copy it. New keys can take a minute to work.

## Configure iv

Put the key in the environment, never in `runner.kdl`:

```sh
export MISTRAL_API_KEY=…
```

Then fill a slot in `runner.kdl`:

```kdl
provider main {
    kind "mistral"
    capabilities "tools" "structured_output"
    model "mistral-medium-latest"
    path "mistral:medium"
    reasoning_effort "high"
}
```

Optional: `api_key_env` (default `MISTRAL_API_KEY`), `base_url`,
`max_tokens`, `temperature`, `reasoning_effort`. Which effort values a model
takes varies (Small/Medium: `none` or `high`; Large: `low`/`medium`/`high`);
check <https://docs.mistral.ai/capabilities/reasoning/>.

Models that call tools include `mistral-large-latest`,
`mistral-medium-latest`, `mistral-small-latest`, `devstral-latest` and
`codestral-latest`; see <https://docs.mistral.ai/getting-started/models/> for
the current list and retirements.

## Notes

- Reasoning models reply with `thinking` chunks carrying a signature. iv keeps
  the reply's chunks and sends them back verbatim, so the model keeps its
  reasoning across tool calls.
- Mistral requires tool call IDs of nine alphanumerics. IDs from another
  provider (when a conversation switches to Mistral) are hashed to fit.
