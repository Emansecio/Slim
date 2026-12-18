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
