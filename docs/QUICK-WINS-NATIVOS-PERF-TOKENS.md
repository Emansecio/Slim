# 10 Quick Wins Nativos de Performance e Economia de Tokens

Data de referência: `2026-12-19` (branch `perf/antigravity-shared-agy-sessions`).

Escopo: melhorias 100% nativas em `slim-core`, aplicáveis a qualquer provedor e modelo. Nenhuma proposta exige recursos específicos de API, quebra estabilidade de prompt cache ou altera contratos de segurança/auditoria.

> **Nota sobre estimativas:** os valores abaixo combinam evidências diretas de bytes/código inspecionados no repositório com faixas típicas de uso. Antes de consolidar cada mudança, meça com o teste ou benchmark indicado na respectiva seção.

## Resumo executivo

| # | Quick win | Foco | Impacto estimado | Esforço | Risco |
|---|---|---|---|---|---|
| 1 | Corrigir `shell_fold` para `command + args` e cobrir `then_run` | Tokens | -50% a -85% em saídas de build/teste/lint (~300 a 3.000 tokens/chamada) | P (~2-3h) | Baixo |
| 2 | Elidir `patch` multi-arquivo (`files:[...]`) no `ChannelOverlay` e no `history_elision` | Tokens | -500 a -5.000+ tokens por turno subsequente após cada patch multi-arquivo | P (~2-3h) | Baixo |
| 3 | Projetar argumentos concluídos antes de serializar a compactação | Tokens + latência | -30% a -60% no prefill de compactação; -20% a -40% na latência | P (~1-2h) | Baixo |
| 4 | Unificar a chave do cache de validação entre `script` e `args` | Latência + tokens | 0 ms em retestes entre formatos equivalentes + mais elisão de `shell` duplicado | P (~1-2h) | Baixo |
| 5 | Especular `mcp__*` read-only e leituras de sessão durante o stream SSE | Latência | -50 a -400+ ms por turno em fluxos com MCP read-only/artifacts/histórico | M (~4-6h) | Médio-baixo |
| 6 | Definir variáveis anti-ruído por padrão no `ProcessRunner` | Tokens + CPU/I/O | -5% a -20% em bytes brutos de CLIs coloridas/interativas; sem travar em pager | PP (~30 min) | Muito baixo |
| 7 | Redação single-pass com `AhoCorasick` e mutação in-place | CPU + RAM | -50% a -85% em CPU e alocações de redação com múltiplos segredos | P (~2h) | Baixo |
| 8 | Eliminar walk duplo no Turno 1 e enxugar o formato de `initial_paths` | TTFT + tokens | -20% a -50% no preparo local do Turno 1 (cache miss) e -80 a -160 tokens | P-M (~3h) | Baixo |
| 9 | Cortar rodapés verbosos repetidos no `search` | Tokens | -40 a -65 tokens por busca com contexto ou sem hits (~400 a 1.500/sessão) | PP (~1h) | Muito baixo |
| 10 | Reaproveitar slab e outline em cache no `smart_unbounded_overview` | Latência + RAM | -70% a -95% em CPU/alocações de `read` aberto em arquivos quentes > 6 KiB | PP (~1h) | Muito baixo |

---

## 1. Corrigir `shell_fold` para `command + args` e cobrir `then_run`

### Onde
- [`crates/slim-core/src/runtime/presentation.rs#L196-L208`](../crates/slim-core/src/runtime/presentation.rs#L196-L208) (`presentation_plan_with_base_tokens`)
- [`crates/slim-core/src/runtime/shell_fold.rs#L26-L93`](../crates/slim-core/src/runtime/shell_fold.rs#L26-L93) (`detect_flavor`, `fold_shell_output`)
- [`crates/slim-core/src/tools/mod.rs#L1362-L1425`](../crates/slim-core/src/tools/mod.rs#L1362-L1425) (`THEN_RUN_PASSED` e concatenação `edited.output.push_str(&shell.output)`)
- [`crates/slim-core/src/tools/schema.rs#L78-L96`](../crates/slim-core/src/tools/schema.rs#L78-L96)

### Como funciona hoje
Para `result.name == "shell"`, `presentation_plan_with_base_tokens` lê apenas `v.get("command")` e ignora `v.get("args")`. Para `patch` e `write` com `then_run`, `tools/mod.rs` anexa `shell.output` cru logo após `\nthen_run: passed\n` ou `\nthen_run: failed...`, e `presentation.rs` pula o folding porque `result.name` vale `"patch"` ou `"write"`, distinto de `"shell"`.

### Por quê (causa raiz)
O próprio schema em `schema.rs` instrui o modelo a preferir `command+args` no `shell` e anexar testes/checks em `then_run` no último `patch`/`write`. Quando o modelo segue o contrato, `detect_flavor("cargo", ...)` falha porque espera strings como `"cargo "` e `" test"` no mesmo texto, e todo output de `then_run` trafega cru até `max_result_bytes`.

### Como melhorar
1. Criar o helper `effective_shell_command(value: &Value) -> Option<String>` que concatena `command` e os itens string de `args` separados por espaço.
2. Usar esse helper no ramo `result.name == "shell"` em `presentation.rs`.
3. Adicionar tratamento em `presentation.rs` para `patch`/`write` quando houver `then_run` no JSON de argumentos: localizar o marcador `\nthen_run: `, extrair o comando de `v.get("then_run")`, aplicar `fold_shell_output` apenas ao sufixo de saída do shell e preservar intactos o cabeçalho `patched`/`written` e a linha `then_run:` (necessários para `mode.rs` e `CausalGovernor`).
4. Manter `lossy = true` no `effective_output` para que a saída bruta seja materializada em artifact.

### Estimativa e verificação
- **Estimativa:** redução de **50% a 85% nos tokens** de saídas de build, teste e lint quando `command+args` ou `then_run` é usado (~300 a 3.000 tokens economizados por chamada).
- **Esforço:** P (~2-3h).
- **Risco:** baixo.
- **Verificação:** adicionar testes unitários em `presentation.rs` e `shell_fold.rs` cobrindo `shell` com `command+args` e `patch`/`write` com `then_run` passando e falhando.

---

## 2. Elidir `patch` multi-arquivo (`files:[...]`) no `ChannelOverlay` e no `history_elision`

### Onde
- [`crates/slim-core/src/runtime/mode.rs#L288-L292`](../crates/slim-core/src/runtime/mode.rs#L288-L292) (`tool_result_matches_success`)
- [`crates/slim-core/src/runtime/mode.rs#L469-L496`](../crates/slim-core/src/runtime/mode.rs#L469-L496) (`project_call_indexed`)
- [`crates/slim-core/src/tools/mod.rs#L2572-L2579`](../crates/slim-core/src/tools/mod.rs#L2572-L2579) (`execute_patch`)
- [`crates/slim-core/src/runtime/history_elision.rs#L260-L267`](../crates/slim-core/src/runtime/history_elision.rs#L260-L267), [`#L333-L335`](../crates/slim-core/src/runtime/history_elision.rs#L333-L335), [`#L784-L787`](../crates/slim-core/src/runtime/history_elision.rs#L784-L787), [`#L816`](../crates/slim-core/src/runtime/history_elision.rs#L816)

### Como funciona hoje
Em modo multi-arquivo, `execute_patch` retorna saída iniciando com `"atomic multi-file patch (N files):\n..."`. Porém, `mode.rs:291` e `history_elision.rs:333,786,816` checam somente `content.starts_with("patched ")`. Além disso, `project_call_indexed` só elide chaves de topo (`edits`, `expected`, `replacement`), deixando `files` intacto, e `tool_call_path` em `history_elision.rs:266` lê apenas o `path` de topo.

### Por quê (causa raiz)
Nenhum `patch` atômico multi-arquivo recebe elisão de argumentos no `ChannelOverlay`, nem libera leituras ou erros antigos dos arquivos extras no `history_elision`, nem entra no micro-prune. Os blocos `expected`/`replacement` de todos os arquivos extras permanecem no fio em todos os turnos seguintes até a compactação.

### Como melhorar
1. Reconhecer `content.starts_with("patched ") || content.starts_with("atomic multi-file patch (")` em `mode.rs:291` e `history_elision.rs:333,786,816`.
2. Em `mode.rs:469-496`, quando `files` for um array, substituir os `edits` de cada entrada (ou resumir o array preservando caminhos, contagem de edits e `sha256`).
3. Em `history_elision.rs`, extrair também os caminhos listados dentro de `files` para alimentar `latest_mutation`, mantendo a checagem de recibo bem-sucedido para preservar chamadas falhas.

### Estimativa e verificação
- **Estimativa:** economia de **500 a 5.000+ tokens por turno subsequente** após cada `patch` multi-arquivo (efeito cumulativo até a compactação).
- **Esforço:** P (~2-3h).
- **Risco:** baixo.
- **Verificação:** testes unitários em `mode.rs` e `history_elision.rs` validando elisão após sucesso, preservação após erro e liberação de leituras antigas nos arquivos extras.

---

## 3. Projetar argumentos concluídos antes de serializar a compactação

### Onde
- [`crates/slim-core/src/runtime/compaction_foreground.rs#L1116-L1127`](../crates/slim-core/src/runtime/compaction_foreground.rs#L1116-L1127) (`run_summary_calls_inner`)
- [`crates/slim-core/src/context/pi_compaction/serialize.rs#L123-L165`](../crates/slim-core/src/context/pi_compaction/serialize.rs#L123-L165) (`render_tool_call`)
- [`crates/slim-core/src/runtime/mode.rs#L322-L354`](../crates/slim-core/src/runtime/mode.rs#L322-L354) (`project_completed_writes`)

### Como funciona hoje
`run_summary_calls_inner` clona `preparation` e chama `elide_superseded_tool_outputs` em `messages_to_summarize` e `turn_prefix_messages`, mas não aplica `project_completed_writes`. Na serialização, `render_tool_call` trunca cada string de argumento individualmente em `TOOL_ARGUMENT_MAX_CHARS = 2000`.

### Por quê (causa raiz)
Um `patch` concluído com 8 edits envia até `16 * 2.000 = 32.000` chars de código já aplicado ao prompt de sumarização. Chamadas grandes de `write`, `subagent` e `mcp` também carregam até 2.000 chars por campo, inflando tokens de prefill e latência da compactação em qualquer modelo.

### Como melhorar
1. Expor `pub(super) fn elide_completed_call_arguments_in_place(messages: &mut [ProviderMessage])` em `mode.rs`, reaproveitando `project_completed_writes` sem restaurar os originais (pois opera sobre cópia temporária).
2. Invocar esse helper em `compaction_foreground.rs` logo após `elide_superseded_tool_outputs` para `messages_to_summarize` e `turn_prefix_messages`.
3. Manter argumentos de chamadas falhas intactos (já garantido pela validação de recibo em `project_call_indexed`).

### Estimativa e verificação
- **Estimativa:** redução de **30% a 60% nos tokens de entrada da compactação** em sessões com edições frequentes e **20% a 40% menos latência** na chamada de sumarização.
- **Esforço:** P (~1-2h).
- **Risco:** baixo.
- **Verificação:** teste unitário em `compaction_foreground` confirmando que argumentos concluídos de `write`/`patch` aparecem elididos em `SummaryRequest.prompt` e chamadas falhas ficam preservadas.

---

## 4. Unificar a chave do cache de validação entre `script` e `args`

### Onde
- [`crates/slim-core/src/tools/validation_cache.rs#L86-L116`](../crates/slim-core/src/tools/validation_cache.rs#L86-L116) (`normalize_validation`, `normalized_cacheable_validation_strs`)
- [`crates/slim-core/src/tools/validation_cache.rs#L191-L223`](../crates/slim-core/src/tools/validation_cache.rs#L191-L223) (`normalized_cacheable_validation_tokens`, `parse_env_prefix`)
- [`crates/slim-core/src/runtime/history_elision.rs#L263-L265`](../crates/slim-core/src/runtime/history_elision.rs#L263-L265) (`plan_elisions`)

### Como funciona hoje
`validation_cache.rs` prefixa a chave com `mode_tag` (`"script"` ou `"args"`). Já `history_elision.rs` indexa chamadas `shell` pela string JSON bruta `call.arguments`.

### Por quê (causa raiz)
Como `split_command_tokens` já rejeita metacaracteres de shell (`;`, `|`, `&`, `>`, `<`, `$`, etc.), `shell {command: "cargo test -p slim-core"}` e `shell {command: "cargo", args: ["test", "-p", "slim-core"]}` executam exatamente o mesmo `argv`. O `mode_tag` gera cache miss falso entre agente pai, subagentes e reexecuções, enquanto a comparação literal de JSON impede elisão de saídas de `shell` repetidas com formatação ou forma diferente.

### Como melhorar
1. Remover `mode_tag` da chave em `normalized_cacheable_validation_tokens`, canonizando ambos os formatos para `tokens.join("\0")`.
2. Ajustar `parse_env_prefix` (`L201-L223`) para iniciar em índice `0` sem esperar `"args" | "script"`.
3. Normalizar a chave de `shell` em `history_elision.rs:263-265` a partir de `(command, args)` canonizados quando não houver metacaracteres.

### Estimativa e verificação
- **Estimativa:** retorno em **0 ms** (no lugar de segundos ou dezenas de segundos) nos retestes entre formatos equivalentes, somado a maior taxa de elisão de `shell` duplicado.
- **Esforço:** P (~1-2h).
- **Risco:** baixo (manter rejeição estrita de comandos com aspas ou metacaracteres em `split_command_tokens`).
- **Verificação:** teste em `validation_cache.rs` provando hit cruzado entre `script` e `args`, e teste em `history_elision.rs` para `shell` equivalente.

---

## 5. Especular `mcp__*` read-only e leituras de sessão durante o stream SSE

### Onde
- [`crates/slim-core/src/runtime/speculative.rs#L215-L278`](../crates/slim-core/src/runtime/speculative.rs#L215-L278) (`StreamSpeculatorConfig`, `is_readonly_direct_mcp`)
- [`crates/slim-core/src/runtime/speculative.rs#L621-L626`](../crates/slim-core/src/runtime/speculative.rs#L621-L626) (`dispatch_complete_call`)
- [`crates/slim-core/src/runtime/tool_batch.rs#L206-L240`](../crates/slim-core/src/runtime/tool_batch.rs#L206-L240) (`run_pool_job`)
- [`crates/slim-core/src/runtime/tool_schedule.rs#L41-L68`](../crates/slim-core/src/runtime/tool_schedule.rs#L41-L68)

### Como funciona hoje
`StreamSpeculator` já identifica `is_readonly_direct_mcp(name)` para não abrir barreira de hazard, e `tool_schedule.rs` já classifica `artifact_read`, `history_recall`, `skill` e MCP com `readOnlyHint: true` como `SnapshotRead`. Ainda assim, `dispatch_complete_call` em `speculative.rs:621-626` retorna cedo sem disparar essas chamadas.

### Por quê (causa raiz)
RPCs MCP read-only (tipicamente 50 a 500 ms) e leituras de `artifact_read`/`history_recall` ficam paradas esperando o stream inteiro da LLM terminar, colocando essa latência em série no caminho crítico do turno.

### Como melhorar
1. Estender `StreamSpeculatorConfig` com handles opcionais para `artifact_store`, `known_artifact_ids` e `session_history_archive` (`mcp` já está presente).
2. Adicionar variantes em `SpeculativeOutcome` para chamadas assíncronas read-only (`mcp__*` com `readOnlyHint: true`, `artifact_read`, `history_recall`).
3. Disparar essas tasks assim que o JSON de argumentos fechar sem hazard aberto, respeitando `spec_cancel`, `run_cancel` e redação.
4. Consumir o resultado especulativo em `run_pool_job` (`tool_batch.rs`), mantendo fallback normal se houver cancelamento ou mudança de estado.

### Estimativa e verificação
- **Estimativa:** redução de **50 a 400+ ms por turno** em fluxos que consultam MCP read-only, artifacts ou histórico da sessão.
- **Esforço:** M (~4-6h).
- **Risco:** médio-baixo (garantir fail-closed para MCP sem `readOnlyHint: true` e cancelamento limpo em abort ou detecção de segredo).
- **Verificação:** teste com conexão MCP mockada com latência artificial em `speculative.rs` e `tool_batch.rs`.

---

## 6. Definir variáveis anti-ruído por padrão no `ProcessRunner`

### Onde
- [`crates/slim-core/src/process.rs#L417-L441`](../crates/slim-core/src/process.rs#L417-L441) (`ProcessRunner::run_observed`)
- [`crates/slim-core/src/tools/shell.rs#L553-L596`](../crates/slim-core/src/tools/shell.rs#L553-L596)

### Como funciona hoje
O `ProcessRunner` injeta apenas `PYTHONIOENCODING=utf-8` por padrão nos subprocessos.

### Por quê (causa raiz)
Sem `NO_COLOR`, `CLICOLOR`, `GIT_PAGER`, `PAGER` e `CARGO_TERM_PROGRESS_WHEN`, várias CLIs emitem códigos ANSI, barras de progresso com `\r`, spinners ou tentam abrir paginador. Isso infla os bytes nos pipes (cap de 8 MiB), aumenta CPU no sanitizer caractere-a-caractere de `shell.rs` e pode vazar ruído em saídas curtas que ficam abaixo do limiar do `shell_fold`.

### Como melhorar
Definir em `process.rs:418-426`, apenas quando ausentes em `std::env::var_os(...)` (preservando overrides explícitos):
- `NO_COLOR=1`
- `CLICOLOR=0`
- `GIT_PAGER=cat`
- `PAGER=cat`
- `CARGO_TERM_PROGRESS_WHEN=never`

### Estimativa e verificação
- **Estimativa:** **5% a 20% menos bytes brutos** em saídas de CLI coloridas/interativas, menor CPU de sanitização e eliminação de travamentos por pager.
- **Esforço:** PP (~30 min).
- **Risco:** muito baixo.
- **Verificação:** teste unitário em `process.rs` checando aplicação dos defaults e preservação de overrides explícitos.

---

## 7. Redação single-pass com `AhoCorasick` e mutação in-place

### Onde
- [`crates/slim-core/src/runtime/redaction.rs#L3-L55`](../crates/slim-core/src/runtime/redaction.rs#L3-L55), [`#L78-L80`](../crates/slim-core/src/runtime/redaction.rs#L78-L80), [`#L115-L158`](../crates/slim-core/src/runtime/redaction.rs#L115-L158)
- [`crates/slim-core/Cargo.toml#L14`](../crates/slim-core/Cargo.toml#L14) (`aho-corasick = "1"`)

### Como funciona hoje
`redact_message` chama `self.redact_sensitive(&campo)` em todos os campos (`content`, `recorded_content`, `name`, `tool_call_id`, `call.id`, `call.name`, `call.arguments`, blocos `Text`), alocando uma nova `String` por campo mesmo quando nenhum segredo bate, ignorando o helper `redact_sensitive_in_place` já existente. Além disso, `redact_in_place` e `redact_values` fazem duas passadas por segredo (`O(S * N)`).

### Por quê (causa raiz)
Com tokens e chaves registrados em sessões reais, toda passagem sobre histórico, tool calls e batches paga alocações extras no heap e múltiplas varreduras sobre textos grandes. A crate `aho-corasick` já é dependência direta de `slim-core`.

### Como melhorar
1. Armazenar `Option<Arc<AhoCorasick>>` (com `MatchKind::LeftmostLongest`) em `SensitiveValues`, reconstruído apenas em `register_sensitive_value`.
2. Atualizar `redact_in_place` e `redact_values` para testar e substituir em uma passada `O(N)` usando o autômato.
3. Trocar `redact_message` para usar `redact_sensitive_in_place` nos campos `String` e só realocar `recorded_content: Option<Arc<str>>` quando `ac.find(&recorded).is_some()`.
4. Preservar `sensitive_values.0` (ou encapsular acesso) para não impactar os chamadores externos atuais.

### Estimativa e verificação
- **Estimativa:** redução de **50% a 85% em CPU e alocações de redação** em históricos médios/longos (especialmente com >5 segredos registrados).
- **Esforço:** P (~2h).
- **Risco:** baixo (validar equivalência da precedência por comprimento decrescente via `LeftmostLongest`).
- **Verificação:** testes existentes em `redaction.rs` e microbenchmark comparando `redact_messages` antes/depois (com e sem match).

---

## 8. Eliminar walk duplo no Turno 1 e enxugar o formato de `initial_paths`

### Onde
- [`crates/slim-core/src/runtime/workspace.rs#L100-L161`](../crates/slim-core/src/runtime/workspace.rs#L100-L161) (`initial_workspace_context`)
- [`crates/slim-core/src/runtime/workspace.rs#L280-L294`](../crates/slim-core/src/runtime/workspace.rs#L280-L294) (`initial_paths`)
- [`crates/slim-core/src/context/repo_map.rs#L70-L144`](../crates/slim-core/src/context/repo_map.rs#L70-L144) (`build_repo_map`)
- [`crates/slim-core/src/project_index/mod.rs#L566-L574`](../crates/slim-core/src/project_index/mod.rs#L566-L574) (`snapshot_files`)

### Como funciona hoje
Em cache miss no Turno 1, `initial_workspace_context` executa um `WalkBuilder` em `initial_paths` e logo em seguida outro `WalkBuilder` em `build_repo_map`, mesmo já tendo obtido `daemon = crate::project_index::for_workspace(&canonical)` na linha 109. Além disso, `initial_paths` serializa a lista de caminhos como array JSON (`["a.rs","src/",...]`) seguida de objeto JSON (`{"workspace_is_git_repository":true}`).

### Por quê (causa raiz)
O segundo traversal de filesystem aumenta o TTFT do Turno 1 em repositórios médios/grandes. Já o envelope JSON adiciona aspas, vírgulas e chaves em toda conversa nova sem ganho semântico para o modelo.

### Como melhorar
1. Quando o `ProjectIndexDaemon` tiver a árvore pronta, alimentar os candidatos de `build_repo_map` via `daemon.snapshot_files(...)` sem abrir segundo `WalkBuilder` (mantendo fallback de walk único quando frio).
2. Trocar o corpo de `initial_paths` por uma lista simples por linha (`a.rs\nsrc/\n...`) e uma linha curta `git: true|false|unknown`, preservando ordenação determinística (prompt cache) e teto de bytes.

### Estimativa e verificação
- **Estimativa:** **20% a 50% menos tempo de preparo local no Turno 1** (cache miss) + **80 a 160 tokens economizados** no prefixo inicial de cada conversa nova.
- **Esforço:** P-M (~3h).
- **Risco:** baixo (ajustar parsers de teste em `workspace.rs:344-346` e validar determinismo da saída).
- **Verificação:** `cargo test -p slim-core --lib runtime::workspace` e `cargo test -p slim-core --lib context::repo_map`.

---

## 9. Cortar rodapés verbosos repetidos no `search`

### Onde
- [`crates/slim-core/src/tools/search.rs#L51-L53`](../crates/slim-core/src/tools/search.rs#L51-L53) (`SEARCH_SKIP_FOOTER`)
- [`crates/slim-core/src/tools/search.rs#L947-L966`](../crates/slim-core/src/tools/search.rs#L947-L966) (`write_search_batch_hits`)
- [`crates/slim-core/src/tools/search.rs#L2384`](../crates/slim-core/src/tools/search.rs#L2384)
- [`crates/slim-core/src/tools/schema.rs#L66`](../crates/slim-core/src/tools/schema.rs#L66)

### Como funciona hoje
Toda busca com `context_lines > 0` anexa entre 165 e 235 bytes explicando a sintaxe de contexto (`'-' marks context, ':' marks hits`, limite de 512 bytes, lembrete de cursor). Toda busca com 0 hits anexa 166 bytes de `SEARCH_SKIP_FOOTER`.

### Por quê (causa raiz)
O schema da tool (`schema.rs:66`) já ensina `` `N: ` hits, `N- ` context `` e `"Repeat args with cursor."` em todos os turnos. Repetir o mesmo parágrafo a cada resultado consome centenas de tokens redundantes em sessões de exploração.

### Como melhorar
1. Emitir aviso de contexto somente quando ocorrer truncamento real (ex.: `[context truncated at 512B]`) ou quando houver cursor ativo exigindo preservar `context_lines`.
2. Encurtar `SEARCH_SKIP_FOOTER` de 166 bytes para ~45 bytes (ex.: `[skipped ignored/vendor/lockfiles; use read/shell]`).

### Estimativa e verificação
- **Estimativa:** **40 a 65 tokens economizados por busca** com contexto ou sem hits (~400 a 1.500 tokens numa sessão típica de investigação).
- **Esforço:** PP (~1h).
- **Risco:** muito baixo (atualizar assert em `search.rs:3578` e testes de rodapé).
- **Verificação:** `cargo test -p slim-core --lib tools::search`.

---

## 10. Reaproveitar slab e outline em cache no `smart_unbounded_overview`

### Onde
- [`crates/slim-core/src/tools/read.rs#L679-L717`](../crates/slim-core/src/tools/read.rs#L679-L717) (`smart_unbounded_overview`)
- [`crates/slim-core/src/tools/mod.rs#L2020-L2034`](../crates/slim-core/src/tools/mod.rs#L2020-L2034) (padrão já otimizado em `execute_read` para `outline: true`)

### Como funciona hoje
`smart_unbounded_overview` (caminho padrão para `read` sem `max_lines` em arquivos > 6 KiB) consulta `try_read_via_slab` apenas para ler `version.len` e descarta o handle. Depois chama `read_full_utf8_for_outline`, que consulta o slab outra vez e clona o arquivo inteiro (`(*cached.text).to_owned()`). Em seguida reexecuta `extract_outline` e fatia todas as linhas em `Vec<&str>` só para exibir as primeiras 35.

### Por quê (causa raiz)
O `CachedFile` do slab já mantém `text: Arc<str>`, `line_count()`, `line_slice(start, end)` e `outline()` memoizado (como `execute_read` já aproveita em `tools/mod.rs:2021-2033`). Repetir lookup, clone integral e parse desperdiça CPU e RAM em leituras abertas de arquivos médios e grandes.

### Como melhorar
1. Reter o `Arc<CachedFile>` da primeira chamada a `try_read_via_slab(canonical)`.
2. Em hit (`!cached.has_nul`), validar `cached.version.len > SMART_READ_OUTLINE_BYTES` e `cached.line_count() > SMART_READ_OUTLINE_LINES`.
3. Usar `cached.outline()` diretamente e montar o preview somente com `1..=preview_end` via `cached.line_slice`, sem clonar o texto inteiro.
4. Preservar o caminho de disco como fallback quando o arquivo ainda estiver fora do slab.

### Estimativa e verificação
- **Estimativa:** redução de **70% a 95% em CPU e alocação de RAM** em `read` sem limite sobre arquivos quentes > 6 KiB (complexidade passa de `O(tamanho_arquivo)` para `O(35 linhas)`).
- **Esforço:** PP (~1h).
- **Risco:** muito baixo.
- **Verificação:** `cargo test -p slim-core --lib tools::read` e teste garantindo paridade exata de saída entre caminho slab e fallback de disco.

---

## Ordem sugerida de execução

1. **Onda 1 (maior retorno imediato em tokens, baixo risco):** #1, #2, #3 e #9.
2. **Onda 2 (latência e CPU no hot path):** #4, #6, #7 e #10.
3. **Onda 3 (paralelismo e TTFT):** #8 e #5.
