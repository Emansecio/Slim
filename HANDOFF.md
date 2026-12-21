# HANDOFF — slim-core: redução de linhas e simplificação (fase 1)

## Objetivo

Investigar `crates/slim-core` e reduzir linhas de código sem perda de qualidade.
Esta fase entrega a primeira tranche, verificada, e o mapa das próximas.

## Estado atual (feito nesta fase)

1. **Adaptador compartilhado de gateway Chat Completions**
   - Novo `crates/slim-core/src/provider/hosted_chat.rs` (239 linhas):
     `HostedChatAdapter<F: HostedChatFlavor>` com o `impl ProviderAdapter` completo.
   - `provider/clinepass.rs`: 415 → 239 linhas; `provider/open_design.rs`: 525 → 347 linhas.
   - `ClinePassAdapter` e `OpenDesignAdapter` passam a ser aliases do tipo genérico.
     Assinaturas públicas (`new`, `with_*`) não mudaram; nenhum chamador foi editado.
2. **Construtor nomeado de erro**
   - `ProviderError::invalid(message)` no lugar de
     `ProviderError::InvalidResponse { message }`: 135 sítios, dos quais 134 convertidos
     automaticamente e 1 ajustado à mão.
3. **Hash de mensagem compartilhado**
   - `provider::hash_message_identity` substitui 3 cópias do laço de
     `content_blocks` + `tool_calls` (`chat_input_fingerprint`,
     `anthropic_input_fingerprint`, `codex_input_fingerprint`).
   - `devin` e `antigravity` mantêm o hash próprio (semântica diferente de propósito).

Resultado medido nos arquivos alterados: −197 linhas líquidas
(`clinepass` −164, `open_design` −175, `hosted_chat` +239, varredura de erro −97).

## Checks executados

- `cargo check -p slim-core --lib` → limpo, sem avisos.
- `cargo check -p slim-cli --lib` → limpo.
- `cargo test -p slim-core --lib provider::` → 228 passam, 1 falha pré-existente
  (`provider::qoder::tests::qoder_acp_turn_mcp_bridge_permission_and_quota_usage_roundtrip`).
  A mesma falha ocorre sem as edições desta fase: vem das mudanças pendentes em
  `provider/qoder/*` na árvore de trabalho (passa em `HEAD`).
- `cargo test -p slim-core --test providers` → 123 passam, 2 falhas também presentes em `HEAD`
  (`anthropic_request_marks_the_system_prompt_not_the_tools_with_cache_control`,
  `sol_preserves_reasoning_and_tools_in_normal_and_fast_requests`).
- `cargo test -p slim-core --lib runtime::stream_normalizer` (5), `session::manual_journal` (26),
  `provider::open_design` (3) → todos passam.

## Próximo passo (maior ganho restante, em ordem)

1. `provider/antigravity/mod.rs` (1655) + `provider/qoder/mod.rs` (1297): ~1.100 linhas
   estruturalmente idênticas. Extrair um `AcpFlavor` no molde de `OpenCodeFlavor`.
2. `provider/command_code.rs` (151) e `provider/xai.rs` (158): adotar o padrão de
   `hosted_chat`/`WireAdapter` e remover o `impl ProviderAdapter` escrito à mão.
3. `provider/devin.rs`: última cópia do laço de hash de `content_blocks`.
4. Tabelas de modelos: 1.208 linhas em `const MODELS`; compactar com `#[rustfmt::skip]`
   (uma entrada por linha) sem perder dados.
5. Módulos de teste dentro de `src` somam 41.203 linhas; extrair helpers repetidos antes
   de qualquer corte.

## Caminhos

- `crates/slim-core/src/provider/hosted_chat.rs` (novo)
- `crates/slim-core/src/provider/clinepass.rs`
- `crates/slim-core/src/provider/open_design.rs`
- `crates/slim-core/src/provider.rs` (`ProviderError::invalid`, `hash_message_identity`)
- `crates/slim-core/src/provider/codex.rs`

---

# HANDOFF — provider nativo `gemini-web2api` (2026-12-21)

## Objetivo

Integrar o serviço local Gemini-Web2API (`127.0.0.1:8007`, cota do Gemini Web)
como provedor nativo do Slim, com o mesmo identificador usado no Pi e no OpenCode.

## Estado atual

- Novo `ProviderKind::GeminiWeb2Api` (`gemini-web2api`) sobre o
  `HostedChatAdapter` compartilhado: `crates/slim-core/src/provider/gemini_web2api.rs`.
- Modelos embutidos de chat: `gemini-auto` (padrão), `gemini-default`,
  `gemini-carbon`, `gemini-neon`, `gemini-helium` — contexto 1.048.576,
  saída 65.536, reasoning `low|medium|high`. Catálogo de `GET /v1/models`
  filtra não-chat (imagem/vídeo/música/GIF/task/deep-research).
- Registry/headless/bound adapter/fast client/auth/`provider_compatible_model`
  ligados nos dois crates. Credencial: `SLIM_API_KEY` > `GEMINI_WEB2API_KEY` >
  slot `gemini-web2api` em `~/.slim/auth.json` (gravado nesta máquina).
- Binário publicado com `./refresh-slim.sh --keep` em `~/.local/bin/slim`.
- Não ligado ainda: entrada de `/login` e grupo no picker `/models` da TUI.
  O startup da TUI aceita `--provider`/`SLIM_PROVIDER`/`active_provider`.

## Checks executados

- `cargo check -p slim-core` e `cargo check -p slim-cli` → limpos
  (2 warnings pré-existentes de dead code no registry).
- `cargo test -p slim-core --test providers gemini_web2api` → 5 passam
  (novo `tests/providers/gemini_web2api_provider.rs`).
- `cargo test -p slim-cli --lib provider_registry` → 1 passa.
- Runtime real: `slim --headless --provider gemini-web2api --model gemini-auto`
  respondeu `OK` só com a chave do `auth.json`; tool `read` executou e retornou
  o conteúdo num workspace mínimo. No checkout grande do Slim, o modelo web
  alucinou `Path not found` sem chamar a ferramenta (1 turno, 0 tool calls) —
  limitação do bridge por prompt do upstream, não do adapter.

## Próximo passo

1. Ligar `LoginProvider::GeminiWeb2Api` no `slim-tui` (login, grupo `/models`,
   `/model <id>` textual, catálogo via `fetch_gemini_web2api_catalog`) e
   rodar `visual_snapshots` se o menu de login mudar.
2. Sem commit/push (não autorizado).

## Caminhos

- `crates/slim-core/src/provider/gemini_web2api.rs`
- `crates/slim-core/tests/providers/gemini_web2api_provider.rs`
- `crates/slim-core/src/provider.rs`, `crates/slim-cli/src/provider_registry.rs`
- `crates/slim-cli/src/bound_adapter.rs`, `headless.rs`, `fast_client.rs`,
  `auth.rs`, `lib.rs`, `cli.rs`
- `docs/reference/CLI-AND-RUNTIME.md` (seção "Gemini Web2API (local)")
