# Relatório de performance do Slim Desktop — 52 oportunidades nativas

**Data:** 2026-11-25
**Escopo:** só o que afeta o Slim Desktop: o harness que ele roda embutido no próprio processo (`~/Slim/crates/slim-core`, `slim-cli`, `slim-lsp`) e o código do app (`app/src`). O Desktop sobe o mesmo motor da TUI (`spawn_embedded_runtime_deferred_with_extras` em `slim-cli/src/tui.rs`), dirigido por `UiChannels` em vez de um terminal, e desenha a tela com egui.
**Foco:** execução de tarefas, chamadas ao modelo, streaming, ferramentas, persistência e interface — tudo que afeta a velocidade.

---

## 0. Como ler este relatório

### 0.1 Método
- Seis auditores leram o código em paralelo, só com leitura (sed/grep/git, sem editar, compilar nem rodar testes), cada um numa área: provider e streaming; loop do agente; ferramentas; Code Mode, MCP e LSP; TUI e CLI; Slim Desktop. Os achados só de TUI de terminal foram retirados desta versão (ver 0.5).
- Cada achado foi cruzado com as auditorias anteriores em `~/Slim/analysis_outputs/` (principalmente `2026-11-13-AUDITORIA-20-AGENTES-BUGS-OTIMIZACOES.md`, `SUGESTOES-PERFORMANCE-2026-09-04.md`, `AUDIT-SPEED-CALLS-TOOLS-READS-2026-09-04.md`, `HUNT-NATIVE-OPT-2026-09-02.md`) e com o `git log`. Só entrou o que **ainda não está implementado** no código atual.
- Uma parte dos achados foi reconferida diretamente no código depois da auditoria (campo **Verificação** de cada item).

### 0.2 Limites
- **Nenhuma estimativa de ganho foi medida.** Os números são deduzidos da leitura do código ou vêm de benches antigos do repositório (o `gauge-prepare-cost` foi rodado em build dev; em release os valores absolutos tendem a ser menores).
- Os números de linha refletem o código lido em 2026-11-25 e podem deslocar com novos commits.
- Nada foi alterado no código.

### 0.3 Convenções
- **Caminhos:** sem prefixo = `~/Slim/crates/slim-core/src/`. Outros crates aparecem como `slim-cli/src/...` e `slim-lsp/src/...`. O Desktop aparece como `app/src/...`.
- **Esforço:** P (pequeno, horas), M (médio, 1–3 dias), G (grande, uma semana ou mais).
- **Risco:** chance de regressão de comportamento, correção ou durabilidade.
- **Confiança:** quão certo é que o problema existe e que a proposta ajuda (não é a certeza do tamanho do ganho).
- **Verificação:** "Conferido" = reconferido diretamente no código depois da auditoria; "Auditor" = confirmado pelo auditor na leitura do código, sem segunda conferência.

### 0.4 Correção em relação ao resumo do chat
O resumo entregue no chat dizia "53 achados" e listava os "10 prioritários" com números trocados. A lista tinha **58 itens, numerados de 1 a 58** (hoje 52, ver 0.5). As duplicatas entre auditores já estão fundidas: o checkpoint por turno e a releitura do JSONL apareceram em dois auditores e viraram os itens 1 e 2. As prioridades corretas estão na seção 1.

### 0.5 Itens removidos por não afetarem o Desktop
A versão anterior tinha 58 itens. Saíram os 6 da seção "TUI e CLI" (antigos 43 a 48: prefixo estável do markdown, wrap sem caminho ASCII, índice de alturas, re-wrap de thinking/tool expandidos, clone do prefixo no caminho alternativo e janela de coalescência fixa). Todos ficam em `slim-tui/src/render.rs`, `markdown.rs` e `runtime.rs`, que desenham a TUI no terminal; o Desktop não usa esse código. Os itens do Desktop foram renumerados de 49–58 para 43–52. Os equivalentes desses problemas no Desktop continuam na lista: 45 (`find_stable_md_split`), 46 (`TurnLayout::sync`) e 47 (grupos de passos).

---

## 1. Prioridades

### 1.1 Os 10 de maior ganho por esforço

| Ordem | Item | Por que primeiro |
|---|---|---|
| 1 | **24** — write/patch zera todos os caches | Esforço P; destrava 23, 26, 27 e o cache do Code Mode |
| 2 | **1** — checkpoint síncrono por prompt | Tira de dezenas de ms a segundos de **todo** prompt |
| 3 | **15** — política de fsync do journal | Esforço P; tira um fsync total de todo batch |
| 4 | **23** — índice de imports quadrático | De ms–segundos para µs por patch |
| 5 | **25** — saída de shell quadrática sob lock global | Shell verboso deixa de ser estrangulado |
| 6 | **6** — cache L4 SQLite no caminho crítico | Hashes e SQLite saem de todo turno |
| 7 | **2** — sessão JSONL relida a cada prompt | Custo cresce com a sessão e é pago antes de todo turno |
| 8 | **34** — MCP serial no Code Mode em Auto | Esforço P; 2–4× em lotes MCP |
| 9 | **4** — cache em disco do catálogo MCP | 1–10 s a menos no primeiro turno de cada processo |
| 10 | **16** — subagentes com caches frios | Esforço P–M; reaproveita leituras entre pai e filhos |

### 1.2 Sequência sugerida de implementação
1. **Rápidos e de baixo risco:** 24, 15, 34, 26, 22, 45, 39, 37 (parte do polling), 12, 33.
2. **Maior impacto no tempo até o primeiro token:** 1, 2, 6, 3, 4, 5.
3. **Caminho de edição e busca:** 23, 25, 27, 28, 29, 30, 31.
4. **Loop e orquestração:** 16, 17, 18, 19, 20, 21.
5. **Prepare do request:** 7, 8, 10, 13; depois 9, 11 e 14, que dependem de medição ou do servidor.
6. **Interface do Desktop:** 43 a 52.

### 1.3 Tabela completa

| # | Achado | Área | Esforço | Risco | Confiança | Verificação |
|---|---|---|---|---|---|---|
| 1 | Checkpoint síncrono por prompt refaz hash do repo | Arranque do turno | M | Médio | Alta | Conferido |
| 2 | Sessão JSONL relida e parseada a cada prompt | Arranque do turno | M–G | Médio | Alta | Conferido |
| 3 | Devin router: AssignModel serial por turno | Arranque do turno | P–M | Médio | Média | Conferido |
| 4 | Espera de MCP sem cache em disco do tools/list | Arranque do turno | M | Médio | Alta | Auditor |
| 5 | Trabalho redundante ao abrir conversa no Desktop | Arranque do turno | P | Baixo | Alta (código) | Auditor |
| 6 | Cache L4 SQLite no caminho crítico, acerto ~0 | Provider | P–M | Baixo | Alta | Conferido |
| 7 | Prepare com ~7 passadas sobre o histórico | Provider | M–G | Médio | Alta | Auditor |
| 8 | Ajustes pós-prepare reparseiam o corpo | Provider | M | Baixo–Médio | Alta | Auditor |
| 9 | Fim antecipado em HTTP/1.1 descarta conexão | Provider | P | Baixo | Média | Auditor |
| 10 | xAI delta reparseia segurando o lock | Provider | P–M | Baixo | Alta | Auditor |
| 11 | Barreira de prefixo libera nos headers | Provider | P | Baixo | Baixa | Auditor |
| 12 | Microalocações por evento SSE | Provider | P–M | Baixo | Alta (desperdício) | Conferido |
| 13 | Cópias do corpo de upload | Provider | P | Baixo | Alta | Auditor |
| 14 | Compressão do corpo do request | Provider | M | Alto | Baixa | Auditor |
| 15 | Política de fsync do journal | Loop | P | Baixo | Alta | Conferido |
| 16 | Subagentes com caches de tools frios | Loop | P–M | Baixo–Médio | Média–Alta | Conferido |
| 17 | Shell só leitura sempre barreira serial | Loop | M | Médio | Média | Conferido |
| 18 | Compactação especulativa só em certos batches | Loop | P | Médio | Média–Alta | Conferido (parcial) |
| 19 | Retenção e cópias na persistência (validador O(n²)) | Loop | M–G | Médio | Alta (código) | Auditor |
| 20 | Artefatos gravados duas vezes, hash repetido | Loop | P | Baixo | Alta | Auditor |
| 21 | Fila de eventos cheia bloqueia o worker | Loop | M | Baixo | Média | Auditor |
| 22 | usage_since O(eventos) por turno | Loop | P | Nulo | Alta | Auditor |
| 23 | Índice de imports reconstruído, custo quadrático | Ferramentas | M | Baixo | Alta | Conferido |
| 24 | write/patch zera caches; eco do FSEvents | Ferramentas | P | Baixo | Alta | Conferido |
| 25 | JobOutput::append quadrático sob mutex global | Ferramentas | M | Médio | Alta | Conferido |
| 26 | Busca em subdiretório cria daemon novo | Ferramentas | P | Baixo | Alta | Conferido |
| 27 | Árvore refeita por inteiro a cada evento | Ferramentas | M | Médio | Alta | Auditor |
| 28 | Motor de busca serial, linha a linha, com walk | Ferramentas | M–G | Médio | Alta | Auditor |
| 29 | Trigram: warm serial, dedup lento, falso negativo | Ferramentas | M | Baixo | Alta | Auditor |
| 30 | workspace_tree_digest refaz walk e stats | Ferramentas | M | Baixo | Média | Auditor |
| 31 | Desperdícios no caminho de leitura | Ferramentas | P | Baixo | Alta | Auditor |
| 32 | Polling de 5 ms em pipes e processos | Ferramentas | M | Médio | Alta | Auditor |
| 33 | Restos antigos (O6, O11) | Ferramentas | P | Baixo | Alta | Auditor |
| 34 | MCP serial no Code Mode em Auto | Code Mode/MCP | P | Médio | Alta | Conferido |
| 35 | Até 4 cópias por resposta MCP | Code Mode/MCP | P–M | Baixo | Alta | Auditor |
| 36 | BM25 do searchTools refeito a cada busca | Code Mode/MCP | M | Baixo | Alta | Auditor |
| 37 | stdio MCP: polling de 50 ms e 2 syscalls por mensagem | Code Mode/MCP | P (G com tokio) | Baixo–Médio | Alta | Conferido |
| 38 | Log MCP abre o arquivo por linha | Code Mode/MCP | P | Baixo | Alta | Auditor |
| 39 | Um reqwest::Client por conexão MCP HTTP | Code Mode/MCP | P | Baixo | Média | Conferido |
| 40 | Ponte JS: argumentos parseados e copiados | Code Mode/MCP | P–M | Baixo | Média | Auditor |
| 41 | LSP: corpo serializado 2× e 2 escritas | LSP | M | Baixo | Média | Auditor |
| 42 | readMany/outlineMany/grepIndex criam threads | Code Mode | P | Baixo | Baixa–Média | Auditor |
| 43 | Persistência regrava a conversa inteira | Desktop | M | Médio | Alta | Conferido |
| 44 | Shader de fundo em resolução cheia a 30 fps | Desktop | P–M | Baixo–Médio | Alta | Conferido |
| 45 | find_stable_md_split relê a resposta toda | Desktop | P | Muito baixo | Alta | Conferido |
| 46 | TurnLayout::sync percorre todas as mensagens | Desktop | M | Médio | Média | Auditor |
| 47 | Grupos de passos recalculados a cada frame | Desktop | P | Baixo | Média | Auditor |
| 48 | Partida lê sessões em série | Desktop | P | Baixo | Alta | Conferido |
| 49 | PNG decodificado na thread da tela | Desktop | P | Baixo | Alta | Auditor |
| 50 | Árvore de arquivos: invalidação total e sort | Desktop | P | Baixo | Média | Auditor |
| 51 | Aba de dados do swarm serializa por frame | Desktop | P | Muito baixo | Alta | Auditor |
| 52 | session(id)/project(id) com busca linear | Desktop | P | Baixo | Média | Conferido |

---

---

## 2. Arranque de cada turno (tempo até o primeiro token)

### 1. Checkpoint por prompt: síncrono e refazendo o hash do repositório inteiro

- **Onde:**
  - `slim-cli/src/headless.rs:1027-1043` — chamada de `capture_turn_checkpoint` antes de `executor.execute_async()`.
  - `checkpoint/mod.rs:61-91` — escolha entre git e backup de arquivos.
  - `checkpoint/git_shadow.rs:40-57, 59-131, 152-187` — comandos git e espera.
  - `checkpoint/file_backup.rs:46-135` — alternativa fora de repositório git.
  - Entrada: `slim-cli/src/tui.rs:7777/7798` → `run_provider_resume_with_preflight_events_interactive_async`. Vale para todo turno da TUI e do Desktop, porque a sessão é sempre durável.
- **Hoje (o problema):**
  - A captura roda dentro de uma `async fn`, **sem `spawn_blocking`**, bloqueando um worker do tokio, e **antes** do primeiro request ao modelo.
  - Em série: `git rev-parse` (refeito a cada turno), `read-tree --empty`, `add -A`, `rm --cached .slim`, `write-tree`, `update-ref`.
  - O `add -A` roda sobre um índice temporário **vazio**. Sem cache de stat, o git lê e refaz o hash de todos os arquivos do worktree a cada prompt (no repo do Slim: ~664 arquivos, ~17 MB).
  - Se `.slim/` não estiver no gitignore, journals e artefatos também passam pelo hash e viram objetos antes de saírem com o `rm`.
  - `run_git_with_index` cria 2 threads leitoras por comando e espera com `try_wait` + `sleep(15ms)` (`git_shadow.rs:92-107`): piso de ~15 ms por comando, ~60 ms só nos 4 comandos com índice.
  - Timeout de 3 s **por comando**. Em repo grande o turno espera segundos e, se estourar, o checkpoint falha em silêncio (`if let Ok(cp)`).
  - Fora de git, `file_backup::capture` percorre o workspace, lê até 32 MiB, calcula SHA-256 de cada arquivo e grava os blobs, a cada turno. Há ~55 MB acumulados em `~/.slim/checkpoints`.
  - O modo Plan/só leitura também paga, porque a TUI liga `allow_plan_loop=true` em `start_active_run`.
- **Como (proposta):**
  1. **Índice sombra persistente** por projeto (ex.: `~/.slim/checkpoints/<hash>/shadow.index`), ou cópia do índice real (`git rev-parse --git-path index`), no lugar de `read-tree --empty`. O `add -A` passa a aproveitar o cache de stat e só refaz o hash do que mudou.
  2. Juntar o `rm --cached` ao add: `git add -A -- . ':(exclude).slim'`.
  3. Rodar a captura em `spawn_blocking` **em paralelo com o streaming** e guardar o `JoinHandle`. Esperar por ele antes da primeira tool que não seja só leitura (`agent_loop.rs:1901`, `execute_batch`; ou no bucket `Mutating` de `runtime/tool_schedule.rs:350`). Por segurança, a barreira pode valer para qualquer tool, já que shell pode alterar arquivos.
  4. Trocar o polling de 15 ms por `wait()` numa thread auxiliar com `recv_timeout`, ou por `tokio::process`.
  5. Guardar o `repo_root` em cache por workspace.
  6. Pular a captura quando o modo não permite escrita.
  7. No `file_backup`, reaproveitar o manifesto anterior por `(size, mtime)` e só refazer o hash do que mudou.
- **Por quê (ganho para o Slim):** é um custo fixo pago antes do primeiro token de **todo** prompt. Estimativa: 80–150 ms no repo do Slim; de centenas de ms a ~3 s em repos grandes. Também libera o worker do tokio que conduz o stream e o MCP.
- **Esforço · Risco · Confiança:** M (P para as partes 2, 4, 5 e 6) · Médio na parte 3 (ordem com edições externas; a barreira garante o checkpoint antes da primeira mutação), baixo no resto · Alta.
- **Verificação:** Conferido. `headless.rs` chama a captura sem `spawn_blocking` e `git_shadow.rs` usa `sleep(15ms)`.
- **Como medir:** cronometrar `capture_turn_checkpoint` num repo grande antes e depois.

### 2. A sessão JSONL é relida e parseada por inteiro a cada prompt, no mesmo processo

- **Onde:**
  - `slim-cli/src/headless.rs:896-912` — `spawn_blocking` → `durable_provider_history` + `JsonlRepo::open_no_repair_expected`.
  - `session/jsonl_repo.rs:168-196` — `parse(&mut file)`, `DurableAppendValidator::from_records` e comparação `parsed.records != expected_records`.
  - `slim-cli/src/headless.rs:951, 987, 1089, 1159, 1520-1541` e `session/resume.rs:43-60`.
  - `slim-cli/src/tui.rs:2654-2700` (`persist_job_metadata` com `open_no_repair`) e `tui.rs:7785-7795` (`preflight_session`).
- **Hoje (o problema):** a parte 1 do SES-01 (HUNT-NATIVE-OPT) já foi feita: o preflight volta via `from_open_repo`. Mas a cada prompt ainda há:
  - parse do arquivo inteiro;
  - comparação profunda de todos os registros;
  - reconstrução do validador durável;
  - `rebuild_provider_history`, que é **descartado** quando `keep_live_history` vale — justamente o caso normal da TUI e do Desktop no mesmo processo;
  - `records.to_vec()` + `summarize`, deixando duas cópias da sessão na memória (preflight e repo);
  - com jobs pendentes, o mesmo arquivo é aberto até 3 vezes.
  - Sessões reais têm 1–4 MB; o teto é 64 MiB (`schema_v2.rs:17`).
- **Como (proposta):**
  1. Manter o `JsonlRepo` (com o lock) e o validador **residentes** no worker da TUI/host entre turnos.
  2. Validar por impressão digital barata: tamanho do arquivo + mtime + identidade do arquivo + último seq/entry id gravado pelo próprio processo.
  3. Só reparsear e reconstruir quando a impressão digital divergir (escrita externa ou retomada a frio).
  4. Testar `keep_live_history` **antes** do rebuild, por `len` + último id.
  5. Compartilhar registros por `Arc<[DurableRecord]>` em vez de `to_vec()`.
- **Por quê:** o custo hoje é O(tamanho da sessão) e é pago antes do primeiro token de cada turno: ~10–50 ms por prompt em sessões típicas, centenas de ms em sessões grandes. O pico de memória também cai à metade.
- **Esforço · Risco · Confiança:** M–G · Médio (mexe na garantia "durable session changed after read-only preflight"; a impressão digital precisa detectar escrita externa) · Alta.
- **Verificação:** Conferido. `jsonl_repo.rs` faz `parse`, `from_records` e a comparação completa.

### 3. Devin com router: o AssignModel faz uma ida e volta serial antes de cada turno

- **Onde:** `provider/devin.rs:2065-2081` (`connect_preflight`), `2504-2535` (`assign_model`), `1716-1739` (`router_prompt`), `547` e `~595-610` (cache e TTL do JWT).
- **Hoje (o problema):** em todo request com `model_router`, o `connect_preflight` chama `assign_model` antes de abrir o stream. O JWT do usuário já tem cache (`JWT_CACHE`, TTL até 900 s), mas a atribuição de modelo não tem nenhum. A entrada do AssignModel é `(cascade_id, chat_model_uid, router_prompt)`, e o `router_prompt` é só a **última mensagem user/developer** (o comentário em `1718-1721` diz que o router avalia o turno atual sozinho). Nos turnos de continuação depois de uma ferramenta, a entrada é idêntica à do turno anterior.
- **Como (proposta):**
  1. Memo `(cascade_id, router_uid, hash(router_prompt)) → (model_uid, assignment_jwt, exp)`, que expira pelo `exp` do JWT de atribuição (mesma lógica de `jwt_cache_ttl`).
  2. Em 401/403, invalidar o memo e refazer, como já é feito com o JWT.
  3. Se o servidor exigir reavaliação a cada request: disparar o AssignModel do próximo turno **durante a execução das tools** (a entrada já é conhecida), escondendo a ida e volta.
- **Por quê:** remove ~100–400 ms do TTFT de cada turno de ferramenta no Devin. Manter o mesmo modelo dentro do run também estabiliza o prompt cache do servidor.
- **Esforço · Risco · Confiança:** P–M · Médio (o router do servidor pode querer reavaliar sempre) · Média.
- **Verificação:** Conferido. `assign_model` é chamado no `connect_preflight` sem cache.

### 4. A espera pelo MCP no primeiro turno, sem cache em disco do tools/list

- **Onde:** `mcp/manager.rs:501-532` (`wait_for_direct_servers`), `mcp/spec.rs:36` (`DEFAULT_MCP_STARTUP_WAIT` = 10 s), `mcp/manager.rs:1523-1633` (`connect_once_cancellable`), `mcp/manager/discovery.rs:469-486` (`ready_sources`), `slim-cli/src/mcp.rs:~355-380`.
- **Hoje (o problema):**
  - A primeira requisição ao modelo de cada sessão espera os servidores "direct" fazerem spawn, `initialize`, `notifications/initialized` e `tools/list` paginado, em sequência.
  - `searchTools` sem servidor só busca nos servidores em `Ready`; os que ainda estão conectando ficam em `unsearched`.
  - O único cache de ferramentas é em memória (`McpServerStatus::Ready{tools}`); `catalog.rs` só guarda nomes. Não há cache em disco.
- **Como (proposta):**
  1. Gravar `Arc<Vec<McpToolSummary>>` + instruções do handshake em `~/.slim/cache/mcp/<hash(spec)>.json`. A chave é um hash canônico de command, args, env, url e headers, **sem os segredos**.
  2. No `new`/`start_background_connect`, ler esse arquivo e expor um status `Ready` provisório, para a primeira requisição e o `searchTools` não esperarem.
  3. Quando o handshake real terminar, comparar as listas e, se mudaram, chamar `bump()` (o mesmo caminho de `tools_stale`).
  4. `tools.call` continua conectando sob demanda.
- **Por quê:** tira de 1 a 10 s do primeiro turno com servidores frios (npx/uvx costumam levar 2–8 s) e evita turnos perdidos com `searchTools` vazio. O ganho vale em todo processo novo, na CLI e no Desktop.
- **Esforço · Risco · Confiança:** M · Médio (pode anunciar uma tool já removida, que falha com erro claro no `call`; invalidar quando o spec mudar) · Alta.
- **Verificação:** Auditor.

### 5. Trabalho redundante ao abrir cada conversa no Desktop

- **Onde:**
  - `slim-cli/src/tui.rs:1107` — `build_code_intelligence` sempre roda, mas em `tui.rs:2311-2314` é substituído por `shared_code_intelligence`.
  - `slim-cli/src/tui.rs:2276` — `OAuthService::production()` por engine, que monta um `reqwest::Client` novo e um worker (`slim-cli/src/oauth/mod.rs:141-171`).
  - `slim-cli/src/tui.rs:1080` — `durable_resume_preflight` com parse completo do JSONL, síncrono na thread que chama `start_engine` (`app/src/slim/host.rs:478-505`).
- **Como (proposta):** pular o build de code intelligence quando a versão compartilhada vier preenchida; reaproveitar um `OAuthService` global no host; mandar o preflight para `spawn_blocking` ou aceitar um preflight pronto vindo do app.
- **Por quê:** abrir uma conversa fica mais leve. Ganho de alguns ms, mais o parse da sessão no resume.
- **Esforço · Risco · Confiança:** P · Baixo · Alta no código, baixa–média no ganho.
- **Verificação:** Auditor.

---

## 3. Provider e streaming

### 6. Cache L4 de respostas (SQLite) no caminho crítico, com acerto perto de zero no loop

- **Onde:**
  - Ativação: `slim-cli/src/headless.rs:1630-1636` (`ProviderCache::default_persistent()` para Loop e Speculative).
  - Lookup: `provider.rs:4497-4532`. Captura: `4580-4610`. Insert: `4802-4815`.
  - Chaves: `provider.rs:6019-6033` (FNV) e `6970-7020` (SHA-256).
  - Elegibilidade: `provider.rs:6855-6868`.
  - SQLite: `cache_db.rs:217-246, 249-273, 455, 465-483`.
- **Hoje (o problema):**
  - Antes de cada envio, no worker do tokio, o código calcula FNV e SHA-256 sobre o corpo inteiro do request.
  - Faz um `SELECT` síncrono sob um `Mutex<Connection>` **global do processo** (`busy_timeout = 5000`); num acerto, ainda um `UPDATE`.
  - Durante o stream, cada evento é clonado em `captured_events` (`events.push(event.clone())`).
  - No fim, `prepare_cached_events` descarta a resposta se houve qualquer tool call, `ResponsesReasoning`, `ChatReasoning` ou `ThinkingBlock`. Com Codex (sempre `include: reasoning.encrypted_content`, `provider/codex.rs:209, 521`) e Claude com thinking, quase nenhum turno do loop pode ir para o cache — e o histórico muda a cada turno. A taxa de acerto no loop tende a zero.
  - Quando a resposta pode ser gravada, o insert faz `INSERT` + `DELETE` por TTL + `SUM(size_bytes)` (varredura), tudo síncrono no worker.
- **Como (proposta):**
  1. Parar a captura no primeiro evento que não pode ir para o cache: em `forward_event`, se for tool call ou reasoning/thinking, `captured_events = None`.
  2. Pular o cálculo da chave persistente e o `SELECT` quando o corpo pede reasoning/thinking, ou depois de K respostas seguidas inelegíveis no mesmo `(adapter, model)`.
  3. Mover `get_provider_response` e `put_provider_response` para `spawn_blocking`; put e prune podem rodar sem esperar o resultado.
  4. Rodar o prune 1 vez a cada N inserts, não em todo insert.
- **Por quê (ganho para o Slim):** tira hashes O(corpo) e I/O de SQLite do tempo até o primeiro token de todo turno, elimina clones por delta e corta o pior caso de segundos quando várias sessões do swarm disputam o mesmo `CacheDb`.
- **Esforço · Risco · Confiança:** P (1, 4), M (2, 3) · Baixo · Alta para o desperdício; o tamanho absoluto em release não foi medido.
- **Verificação:** Conferido (captura com `event.clone()` por evento e descarte por reasoning/tool).

### 7. O prepare faz cerca de 7 passadas lineares sobre o histórico por turno, no worker async

- **Onde:**
  - `provider.rs:8257-8288` (Anthropic: reconstrói o `Value` completo a partir de `ProviderMessage`) e `provider.rs:7526+` (OpenAI).
  - Passadas seguintes: `to_string` (`1902`); `provider_request_components`, que **re-serializa cada item** só para contar bytes (`3008-3050`, `3497-3510`); contagem de caracteres (`1965-1969`); hash canônico por item (`1972`); `thinking_binding` (`1983-1985`); FNV e SHA da chave (item 6); estimativa do preflight (`runtime/request_estimate.rs:32+`).
  - Tudo síncrono dentro do loop async (`agent_loop.rs:1211, 1252-1254, 2793`), sem `spawn_blocking`.
- **Hoje (o problema):** o bench `gauge-prepare-cost` (build dev, `analysis_outputs/2026-09-16-gauge-prepare-cost*.csv`) mediu 4,7 ms @64 KiB, 13 ms @256 KiB e 44 ms @1 MiB por turno. `json_encode_body` (10,4 ms) e `components_items_writer` (10 ms) são duas passadas do mesmo custo. O `CHANGELOG.md:156-158` registra a "serialização dupla do accounting" como proposta **não implementada**, e o código continua igual.
- **Como (proposta, em degraus):**
  1. (P/M) Serializar o array `messages`/`input` item a item com `serde_json::to_writer` no mesmo `Vec`, guardando os offsets. Components e tamanho de cada item saem de graça. O hash por item pode ser feito sobre os bytes do item (fora da Anthropic); na Anthropic, calcular o hash canônico antes de aplicar os marcadores `cache_control`.
  2. (G) Cache de fragmentos por mensagem (bytes codificados + hash), com chave = identidade/conteúdo da `ProviderMessage` + identidade de wire do adapter. Só recodificar as ~3 mensagens finais, onde os marcadores tail/anchor se movem (`2607-2649`, `2655-2700`). Invalidar na compactação.
  3. (P) Enquanto isso não existe, fazer o prepare em `spawn_blocking` quando a estimativa passar de ~256 KiB. O Desktop compartilha um runtime entre sessões (`slim-cli/src/tui.rs:3296-3297`).
- **Por quê:** o custo por turno passa de O(histórico) para O(delta) em sessões longas e libera o worker que também conduz o SSE de outras sessões e do swarm. Somado numa sessão longa, são segundos de CPU.
- **Esforço · Risco · Confiança:** M (1), G (2), P (3) · Médio (estabilidade byte a byte do prefixo para o prompt cache; exige teste de igualdade de bytes contra o caminho atual) · Alta para a duplicação, média para o tamanho em release.
- **Verificação:** Auditor.
- **Como medir:** rodar `bench/gauge-prepare-cost` em release antes e depois.

### 8. Ajustes depois do prepare fazem parse e serializam o corpo inteiro de novo

- **Onde:** `provider.rs:2147-2236` (`adjust_request_reasoning_effort`, parse em `2159`), `2245-2296` (`override_request_model`, `2257`), `4228-4262` (`with_output_limit`, `4238`), e também `3943, 4005, 4086, 4146`. Chamadas em `agent_loop.rs:1262, 1282, 1328, 2806-2811`.
- **Hoje (o problema):** com `model_override`, `deep_reasoning`, limite de recuperação ou teto de saída (janela quase cheia — exatamente quando o histórico é maior), cada turno faz `from_slice` + mutação + `to_string` + `from_http_request_and_value`, e este último recalcula components, hashes e chave de cache. Na prática o prepare custa ~2×, ou mais com dois ajustes.
- **Como (proposta):** levar esses ajustes para dentro do prepare, como overrides de config (model/effort/max_tokens) aplicados ao `Value` antes da única serialização. Alternativa: manter o `Value` no `PreparedProviderRequest` até o envio, com encode tardio.
- **Por quê:** elimina 1–2 passadas completas de parse + encode + accounting por turno nesses modos.
- **Esforço · Risco · Confiança:** M · Baixo–Médio · Alta.
- **Verificação:** Auditor.

### 9. Fim de stream antecipado em HTTP/1.1 descarta a conexão do pool

- **Onde:** `provider.rs:5099-5107` (`break saw_done` e retorno, com o corpo descartado antes do EOF), `5390-5400` (término por `response.completed`/`message_stop`), `5352-5353` (`[DONE]`); pool de 600 s em `3802`.
- **Hoje (o problema):** em HTTP/2 isso só gera RST_STREAM e a conexão continua viva. Em HTTP/1.1, o hyper só devolve a conexão ao pool se o corpo foi lido até o fim. Gateways e proxies que negociam h1 pagam TCP + TLS novos a cada turno, e o pool de 600 s não ajuda.
- **Como (proposta):** depois de `saw_done`, se `response.version() == HTTP_11`, drenar o resto com limite (ex.: `timeout(50ms)` e no máximo 64 KiB) antes de retornar. Antes, logar `response.version()` na telemetria `ProviderCallTelemetry` para saber quais providers negociam h1.
- **Por quê:** ~100–300 ms por turno nos providers em h1; custo zero em h2.
- **Esforço · Risco · Confiança:** P · Baixo · Média (a prevalência de h1 não foi verificada).
- **Verificação:** Auditor.

### 10. xAI delta (previous_response_id) reparseia o corpo inteiro segurando o lock

- **Onde:** `provider.rs:1770-1835` (`let state = self.lock()` em `1771`, mantido durante `from_slice` em `1788` e `to_vec` em `1834`); o fallback em `4955-4966` faz outro parse. Só o xAI ativa esse caminho (`provider/xai.rs:161`).
- **Como (proposta):** no mínimo, clonar o `DeltaChainState` e soltar o lock antes do parse. Com os offsets do item 7, montar o corpo delta como envelope + fatia de bytes dos itens novos, sem parse.
- **Por quê:** uma passada de parse e uma de encode a menos por turno no xAI, e menos disputa no `TurnRouting`.
- **Esforço · Risco · Confiança:** P (lock), M (fatia) · Baixo · Alta.
- **Verificação:** Auditor.

### 11. A barreira de prefixo do swarm libera os seguidores nos headers, não no primeiro evento

- **Onde:** `provider.rs:1446-1580`; `4935-4937` (`guard.finish(status.is_success())` logo depois dos headers); telemetria em `4549-4556`.
- **Hoje (o problema):** o comentário em `1446-1451` assume que os headers chegam depois do prefill. Se o servidor mandar os headers antes, os seguidores do swarm disparam antes de o cache estar escrito: perdem o cache e o líder paga a escrita do mesmo jeito. Se os headers chegam depois, a espera atual está correta.
- **Como (proposta):** comparar `headers_ms` com `first_semantic_ms`, que já estão na telemetria. Se os headers vierem bem antes do primeiro byte, liberar em `FirstByte`/`message_start` (que na Anthropic já traz `cache_creation_input_tokens`).
- **Por quê:** evita que os seguidores percam o prompt cache, o que custa latência e tokens a cada agente do swarm.
- **Esforço · Risco · Confiança:** P · Baixo · Baixa (depende do comportamento do servidor).
- **Verificação:** Auditor.

### 12. Microalocações por evento SSE

- **Onde:** `provider.rs:5373` (`std::mem::take(data)`: o buffer `sse_data` perde a capacidade e realoca do zero a cada evento, via `push_str` em `5361-5362`); `5384` (DOM `Value` por evento); `5570-5571` (`Vec` novo por push); `8664-8672` (thinking duplicado em `ReasoningDelta` + `ThinkingBlock`); `8640-8650` (input de tool: `.cloned().to_string()` e depois parse de novo só para validar).
- **Como (proposta):**
  1. Parsear de `data.trim()` emprestado e depois `data.clear()`, mantendo a capacidade.
  2. Fast path tipado (`#[derive(Deserialize)]` com `&str`/`Cow`) para os 3–4 tipos quentes (`content_block_delta`, `response.output_text.delta`, chunk de chat), com fallback para `Value`.
  3. Passar `&mut Vec` de saída ao redactor.
  4. Remover o parse redundante do input de tool.
- **Por quê:** ~2–4× menos CPU e alocação por delta. É sub-ms por resposta, então a latência percebida muda pouco, mas soma no swarm com várias sessões em streaming.
- **Esforço · Risco · Confiança:** P/M · Baixo · Alta para o desperdício, baixa para o impacto percebido.
- **Verificação:** Conferido (`let payload = std::mem::take(data);` em `provider.rs:5373`).

### 13. Cópias do corpo de upload

- **Onde:** `provider.rs:4885-4887` (`full_body.clone()` em toda tentativa, inclusive a primeira); `provider/devin.rs:2085-2103` (`pending.body` → `body` → `framed`: 3 cópias); `devin.rs:1747` (`encode_tools` e `tools.to_vec()` por turno).
- **Como (proposta):** guardar `full_body` como `bytes::Bytes` (clone O(1); `reqwest::Body: From<Bytes>`). No Devin, reservar os 5 bytes do envelope Connect e escrever no lugar. Memoizar `encode_tools` por `(tools_fp, chat_model_uid)`.
- **Por quê:** menos memcpy (~MB por turno) e pico de memória ~2× menor durante o upload.
- **Esforço · Risco · Confiança:** P · Baixo · Alta (ganho pequeno).
- **Verificação:** Auditor.

### 14. Compressão do corpo do request (experimental)

- **Onde:** o upload vai cru em `provider.rs:4911`. O próprio código reconhece upload lento e soma +1 s a cada 64 KiB no prazo de headers (`4899-4905`). O framer Connect já tem a flag de compressão (`5204-5214`).
- **Como (proposta):** atrás de uma capability por provider, testar `Content-Encoding: gzip/zstd` no request, ou flag 0x01 + `Connect-Content-Encoding` no Devin. Só ativar onde o endpoint aceitar, validado com teste real.
- **Por quê:** um histórico de 1 MiB vira ~150–250 KiB, o que poupa centenas de ms de upload em uplinks lentos.
- **Esforço · Risco · Confiança:** M · Alto (aceitação pelos servidores não verificada) · Baixa.
- **Verificação:** Auditor.

---

## 4. Loop do agente e orquestração

### 15. Política de fsync do journal: fsync total por batch no worker do tokio e uma barreira por output

- **Onde:** `runtime/agent_loop.rs:1915-1924` (chamada de `begin_tools`), `session/manual_journal.rs:115-148` (`begin_tools` → `append_entry(assistant, true)`), `manual_journal.rs:229-230, 259, 301, 374`, `session/jsonl_repo.rs:262-267, 456-483`, `runtime/events.rs:15-22, 43-49` (`journal_io`/`block_in_place`).
- **Hoje (o problema):**
  - `begin_tools` grava a mensagem do assistant com `full_sync = true` (`F_FULLFSYNC` no macOS) em **todo** batch de tools, inclusive batches só de leitura.
  - Essa chamada roda direto no worker do tokio, **fora** de `journal_io`/`block_in_place`, ao contrário do resto do journal.
  - Cada `ToolOutput` gera um append com `AppendSync::Barrier`: uma barreira por chamada.
  - O fato `provider.call.v1`, que é só observabilidade, também usa `Barrier` (`manual_journal.rs:374`), enquanto `ToolFinished` e `ToolProcessFinished` já usam `append_unsynced`.
  - O próprio código registra que `F_FULLFSYNC` é "about 8x slower than the barrier" (`jsonl_repo.rs:466`).
- **Como (proposta):**
  1. Envolver `begin_tools` em `journal_io`.
  2. Usar sync `Full` só quando o batch tiver alguma chamada com `!tool_call_is_read_only`. Leitura pode ser reexecutada no replay, então `Barrier` basta.
  3. Gravar o `ToolOutput` de tools `SnapshotRead` com `append_unsynced` e fazer uma única barreira ao fim da onda (`append_batch` já sincroniza uma vez só; teste em `jsonl_repo.rs:859`).
  4. Gravar `provider.call.v1` sem sync.
- **Por quê:** remove 1 fsync total e N barreiras por turno do trecho entre o fim do stream e a próxima tool, e destrava o worker que o stream do provider e o MCP compartilham. Estimativa: ~5–30 ms por turno, ou 0,2–1 s numa tarefa de 40 turnos.
- **Esforço · Risco · Confiança:** P · Baixo (a durabilidade das mutações não muda: continuam com `Full`) · Alta.
- **Verificação:** Conferido (`begin_tools` chama `append_entry(assistant, true)` sem `journal_io`).

### 16. Subagentes começam com caches de tools frios e revisão de workspace separada

- **Onde:** `runtime/native_subagent.rs:513-549` (`let mut runtime = Runtime::new();` em `539`), `runtime/mod.rs:323`, `tools/mod.rs:431-437, 582-601, 893`.
- **Hoje (o problema):** cada subagente cria `Runtime::new()`, que traz `ToolRegistry::default()` e um `Arc<ToolServices>` **novo**: caches de `read`, snapshots de `list`/`search`, `evidence_cache` LRU e `workspace_revision` próprios. O spawner repassa `code_intel`, MCP, snapshot, skills e as tools congeladas (`frozen_tools_override`), mas não os serviços das tools. Seis subagentes em paralelo refazem as mesmas buscas e leituras sem cache.
- **Como (proposta):** para subagentes **sem worktree**, usar `runtime.tools = parent.tools.clone()` (o `Arc` já é clonável e `speculative.rs` já faz `self.tools.clone()`). `artifact_store` e `sensitive_values` ficam fora do `Arc` e continuam configuráveis por runtime. Subagentes com worktree continuam com cache novo, porque o diretório é outro.
- **Por quê:** evidência reaproveitada entre pai e filhos e entre filhos. E quando um filho escreve, a `workspace_revision` compartilhada invalida o cache do pai corretamente (hoje o pai pode servir leitura velha do próprio cache até outro sinal de invalidação).
- **Esforço · Risco · Confiança:** P–M · Baixo–Médio (alguma disputa pelo `Mutex` do `EvidenceLruCache`) · Média–Alta.
- **Verificação:** Conferido (`Runtime::new()` no spawn do subagente).

### 17. Shell de inspeção só leitura é sempre barreira serial

- **Onde:** `runtime/tool_schedule.rs:57-75` (`is_serial_barrier`), `runtime/speculative.rs:891-904` (uso de `is_allowlisted_readonly_shell_value`), `runtime/tool_batch.rs:634, 770-787`.
- **Hoje (o problema):** `is_serial_barrier` trata todo `"shell"` como barreira (junto com `skill`, `mcp`, `codemode`, `batch_code` e MCP direto). Já existe o classificador `is_allowlisted_readonly_shell_value`, que reconhece git só leitura e comandos seguros, mas ele só é usado na execução especulativa durante o stream.
- **Como (proposta):** no `prepare`, marcar a shell que passa nessa allowlist como snapshot read, para ela entrar no `phase1_snapshot_indices` e no pool paralelo. Manter a allowlist estrita.
- **Por quê:** batches com 2–4 comandos de inspeção (`git diff`, `git log`, `rg`) passam a levar o tempo do mais lento, não a soma: de 100 ms a alguns segundos por batch.
- **Esforço · Risco · Confiança:** M · Médio (efeitos colaterais via hooks ou variáveis de ambiente) · Média.
- **Verificação:** Conferido (`is_serial_barrier` casa `"shell"` sem olhar o comando).

### 18. A compactação especulativa só é disparada em batches com shell, subagent ou codemode

- **Onde:** `runtime/agent_loop.rs:1843-1847` (condição de disparo), `2288-2375` (`maybe_spawn_mid_run_speculative`, limiar em `2321-2327`), compactação bloqueante em `1214-1231`.
- **Hoje (o problema):** `maybe_spawn_mid_run_speculative` só é chamada quando o batch tem uma dessas chamadas. Fora do modo Code, uma sequência de `read`/`search`/`patch` chega ao limiar sem checkpoint pronto, e `compact_for_turn(...).await` faz a chamada de resumo ao modelo no caminho crítico.
- **Como (proposta):** chamar também em `call_provider`, em paralelo com o stream do turno, quando o contexto estiver em 70% ou mais da janela (condição já existente). Alternativa: chamar em qualquer batch. A regra de um checkpoint por ciclo (`has_valid_speculative`) continua limitando o custo.
- **Por quê:** tira do caminho crítico o turno de compactação, que costuma levar de 5 a 30 s.
- **Esforço · Risco · Confiança:** P · Médio (tokens extras quando o resumo não for usado; disputa de rate limit) · Média–Alta.
- **Verificação:** Conferido parcialmente (existência e guardas de `maybe_spawn_mid_run_speculative`; a condição de chamada é do auditor).

### 19. Retenção e cópias de payload no caminho de persistência (validador clonado a cada append)

- **Onde:** `session/jsonl_repo.rs:295, 331`, `session/repository.rs:171-195, 218-254`, `model.rs:385, 408`, `session/manual_journal.rs:230`.
- **Hoje (o problema):**
  - `JsonlRepo.records` guarda **todos** os registros, incluindo o output bruto das tools.
  - `prepare_batch` faz `self.clone()` do validador inteiro (`EntryIndex` com o `BTreeMap` de todas as entries, mais os ledgers) a cada append: O(sessão) por append, O(n²) na sessão. É a S2 de `SUGESTOES-PERFORMANCE-2026-09-04.md`, marcada "ADIAR" e ainda pendente.
  - `push_event` clona cada evento, inclusive `ToolOutput`, para o `Vec` e para o canal; o journal clona o output de novo. No fim existem 4–5 cópias de cada output.
- **Como (proposta):**
  1. Aplicar os appends direto no validador, com rollback em caso de erro, em vez de clonar (o caso comum é 1 registro).
  2. Em `records`, guardar só os Facts dos namespaces que alguém lê (`codemode.rs:1399`, `capability_bridge.rs:104`, `native_todo.rs:387`) e calcular os ledgers de fila e de tools na hora do append.
  3. Usar `Arc<str>` no output de `ToolOutput`.
- **Por quê:** acaba com o custo quadrático no tamanho da sessão e com as cópias múltiplas de cada output (CPU e memória).
- **Esforço · Risco · Confiança:** M–G · Médio (validador durável) · Alta no código, média no ganho.
- **Verificação:** Auditor.

### 20. Artefatos grandes são gravados duas vezes, com hash recalculado

- **Onde:** `session/manual_journal.rs:217-221`, `runtime/presentation.rs:31-32`, `context/artifacts.rs:48-136, 187-245`; limite de 16 KiB em `slim-cli/src/config.rs:72`.
- **Hoje (o problema):** um output acima de 16 KiB recebe `store.put` no journal (sob o mutex, no caminho de `push_runtime_event`) e outro `put` em `materialize_results`. Quando o artefato já existe, o `put` calcula o SHA-256 em `preview`, depois `read` + SHA-256 em `stage`, e de novo `read` + SHA-256 em `commit_staged` (que relê mesmo com `temp_path` `None`).
- **Como (proposta):** reaproveitar o `ArtifactHandle` do journal no `ToolResult`; em `stage`, se o tamanho bater, comparar bytes sem refazer o hash; em `commit_staged` com `temp_path` `None`, retornar direto.
- **Por quê:** para um output de 1 MB, ~4 passadas de SHA-256 e 2 leituras a menos (~5–10 ms por output grande).
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Auditor.

### 21. A fila de eventos cheia bloqueia o worker do tokio

- **Onde:** `model.rs:112-150, 376-395` (`send_interruptible`), `runtime/agent_loop.rs:447`; capacidade 1024 na TUI (`slim-cli/src/tui.rs:7704`) e 256 por subagente.
- **Hoje (o problema):** `push_event` chama `send_interruptible`, que fica num loop de `Condvar::wait_timeout(1ms)` quando a fila enche. Isso é chamado do callback do stream (`normalizer.push`). Deltas de texto são mesclados na cauda (`model.rs:266-278`), mas `ToolStarted`, `ToolOutput` e progresso de chamadas diferentes não. Se a UI (egui ou TUI) atrasar, o stream HTTP e as outras tasks do worker param junto.
- **Como (proposta):** trocar por canal async (`tokio::sync::mpsc` com `send().await`, ou `Notify`), ou pelo menos envolver a espera em `block_in_place`, como já é feito para o fsync.
- **Por quê:** a UI lenta deixa de travar o stream e as outras sessões que dividem o runtime.
- **Esforço · Risco · Confiança:** M · Baixo · Média (só acontece quando a UI atrasa).
- **Verificação:** Auditor.

### 22. usage_since é O(eventos da run) a cada turno

- **Onde:** `runtime/agent_loop.rs:965-975`, `runtime/events.rs:256`; por turno já existe `response_usage(event_start)` (`agent_loop.rs:1585`).
- **Hoje (o problema):** com `max_total_tokens` definido (por exemplo em subagentes com `max_tokens`, `native_subagent.rs:511`), cada turno percorre todos os eventos desde o início do loop.
- **Como (proposta):** acumular o uso no `LoopState` a partir do `response_usage` de cada turno.
- **Por quê:** corta um custo O(n²) na run. Ganho pequeno, risco nulo.
- **Esforço · Risco · Confiança:** P · Nulo · Alta.
- **Verificação:** Auditor.

---

## 5. Ferramentas (índice, busca, edição, shell)

### 23. O índice de imports é reconstruído do zero a cada arquivo atualizado, com custo quadrático

- **Onde:**
  - `project_index/graph.rs:112-143` — `upsert_bytes`: com o grafo pronto (`self.ready`), chama `rebuild_importers_index` em toda atualização.
  - `project_index/graph.rs:145-151` — `remove_rel`, mesma reconstrução.
  - `project_index/graph.rs:833-913` — a reconstrução; varredura de `self.nodes.keys()` com `ends_with` em `894-903`.
  - Chamadores: `project_index/mod.rs:520-587` (`notify_local_write`, no caminho síncrono de patch/write) e `mod.rs:786-795` (`handle_fs_events`, uma chamada por arquivo do lote).
- **Hoje (o problema):**
  - Cada upsert percorre todos os nós e todos os imports. Para cada import, e para até 2 nomes-base × 5 arquivos de índice (`mod.rs`, `index.ts`, `index.tsx`, `index.js`, `__init__.py`), faz `format!` e varre `self.nodes.keys()` inteiro. O custo é O(nós × imports × 10 × nós), sob o write lock do grafo.
  - No próprio repo do Slim (~499 arquivos de código, ~3,3 mil linhas `use`) são ~16 milhões de `ends_with` por reconstrução. Num monorepo TS de 5 mil arquivos, ~100× mais: segundos por patch.
  - Com o item 24, a reconstrução roda **duas vezes por patch**: no aviso local e no eco do FSEvents.
  - Num `git checkout` que toca 500 arquivos, são 500 reconstruções seguidas na thread do FSEvents. Nesse tempo, `query_context_hint` (chamado a cada prompt, `agent_loop.rs:2642`) e as consultas de grafo do code_intel ficam bloqueadas.
- **Como (proposta):**
  1. Reconstruir só sob demanda: o upsert apenas marca `importers_dirty` (que já existe), e a reconstrução acontece na primeira consulta (`imports_and_importers`, `tests_covering`, `impact`) ou numa thread com debounce.
  2. Montar uma única vez um índice de sufixos `HashMap<"stem/arquivo_de_indice", Vec<rel>>`, eliminando a varredura interna de `nodes.keys()`.
  3. Num upsert de conteúdo, reprocessar só as arestas do nó alterado; o índice inteiro só precisa ser refeito quando o conjunto de arquivos muda.
- **Por quê:** tira um custo quadrático do caminho de toda edição: de ms–segundos para µs por patch, e destrava as consultas de contexto durante checkouts.
- **Esforço · Risco · Confiança:** M · Baixo (resultado idêntico; há teste em `graph.rs:1496`) · Alta.
- **Verificação:** Conferido (`upsert_bytes` chama `rebuild_importers_index` quando `ready`; laço com `format!` + `nodes.keys()` + `ends_with`).
- **Como medir:** cronometrar `notify_local_write` após um patch num repo grande.

### 24. Cada write/patch zera todos os caches, e o eco do FSEvents vira mudança externa

- **Onde:**
  - `tools/mod.rs:1291` (`changed`), `1328-1330` e `1448-1452` — chamam `invalidate_workspace_index`, que chega a `daemon.invalidate_workspace()`.
  - `project_index/mod.rs:611-623` — `invalidate_workspace` faz `slab.clear()` e `code_intel_cache.clear()` e incrementa `external_fs_epoch`.
  - `tools/mod.rs:1454-1458` — `notify_local_write(path, None)`.
  - `project_index/mod.rs:540-571` — com `None`, a entrada do slab é removida e o arquivo é relido do disco.
  - `project_index/mod.rs:722-735` — a supressão do eco depende de o slab ainda ter a entrada.
  - `tools/mod.rs:1471-1512` — `notify_external_paths_changed` passa os bytes (`Some(data)`, `1498`), mas termina limpando tudo (`1508`).
- **Hoje (o problema):**
  - O slab (até 128 MiB) e o LRU de code_intel são zerados a cada edição.
  - ~50 ms depois, o eco do FSEvents não acha a entrada no slab e é tratado como mudança externa: o arquivo é relido; trigram e grafo são atualizados de novo (dobrando o item 23); `external_fs_epoch` sobe, o que invalida o cache por caminho do Code Mode (`runtime/codemode/calls.rs:241-247`); `tree_dirty` volta a ser verdadeiro.
  - Na prática, a supressão de eco é código morto.
- **Como (proposta):**
  1. Para mutações com caminho conhecido, **não** chamar `invalidate_workspace()`; usar só `invalidate_observed_workspace` do cache de evidências mais os avisos por caminho.
  2. Passar os bytes escritos: `notify_local_write(path, Some(bytes))`. Patch e write já têm o texto (`synced_text` / `content.text`), então o slab fica quente e o eco é suprimido.
  3. Reservar `invalidate_workspace()` para shell opaco e efeitos incertos.
- **Por quê:** a próxima leitura ou busca depois de um patch vem da RAM, sem SHA-256 refeito; a reindexação dobrada some; o cache do Code Mode deixa de cair a cada escrita. É o item que destrava o restante desta seção.
- **Esforço · Risco · Confiança:** P · Baixo (o slab valida por metadados em `get_matching_meta`) · Alta.
- **Verificação:** Conferido (`invalidate_workspace` limpa slab e code_intel; `notify_local_write(path, None)` em `tools/mod.rs:1457`).

### 25. JobOutput::append é quadrático por chunk e roda sob o mutex global de jobs

- **Onde:** `runtime/shell_jobs.rs:177-366` (append), `368-411` (publish), `1007-1031` (callback). Todo shell no modo Auto passa por `run_inline`/`start` (`1470`, `940`). É o O4 da auditoria de 13/11, só parcialmente corrigido.
- **Hoje (o problema):** dentro do laço, **uma vez por linha**:
  - `job_credential_value_start(&text_pending)` (`230`): copia todo o pendente para minúsculas e roda 9 buscas `match_indices`;
  - `job_pending_key_start(pending)` (`255`): varre todo o pendente atrás de aspas e faz parse JSON;
  - `drain(..count).collect()` (`264`): move o restante do buffer;
  - `publish`: `seek` + `write_all` sem buffer (`390`) e `tail.drain(..remove)` (`408`), que move até 128 KiB por linha quando o tail está cheio;
  - sem quebra de linha, `to_ascii_lowercase` e o `Vec` de nomes são recriados a cada vez (`315-319`).
  - Um chunk de 16 KiB com ~200 linhas vira dezenas de MB de movimentação de memória: teto estimado de poucos MB/s. Como roda sob `state.jobs()`, a thread leitora do pipe para, o pipe enche e o processo filho bloqueia.
- **Como (proposta):**
  1. Processar o chunk numa passada: achar o último `\n`, uma única cópia em minúsculas e uma única detecção de credencial/chave sobre a região de linhas completas, e publicar uma vez por chunk.
  2. Tail amortizado: cortar só ao passar de 2× o orçamento, ou usar `VecDeque<u8>`.
  3. `BufWriter` no log.
  4. Pré-calcular os nomes num `LazyLock`.
  5. Redação fora do lock global (estado do stream num `Mutex` próprio por job).
- **Por quê:** a saída de shell sobe de MB/s para centenas de MB/s; `cargo test`, `npm` e `rg` verbosos deixam de ser estrangulados, e os outros jobs deixam de esperar o lock.
- **Esforço · Risco · Confiança:** M · Médio (redação de segredos; manter os testes em `shell_jobs.rs:1647` e `1941`) · Alta no mecanismo, média no tamanho do ganho.
- **Verificação:** Conferido (`job_credential_value_start`, `job_pending_key_start` e `drain(..count).collect()` dentro do laço).
- **Como medir:** `yes | head -c 50M` como shell job, antes e depois.

### 26. Buscar num subdiretório cria um daemon de índice novo

- **Onde:** `tools/search.rs:1281-1291` (`existing_for_workspace(&canonical_root).or_else(for_workspace(...))` com a raiz **da busca**); `project_index/mod.rs:164-190` e `199-205` (`existing_for_path` escolhe a raiz mais profunda).
- **Hoje (o problema):**
  - `search {path: "crates/x"}` registra um daemon novo, com watcher FSEvents, thread de warm lendo até 12 mil arquivos, snapshot em `~/.slim/cache` e slab de até 128 MiB próprio (até 24 daemons). Enquanto ele aquece, a busca cai na varredura completa.
  - **Risco de resultado errado:** os `notify_local_write` seguintes vão para o daemon do subdiretório (o mais profundo), então o trigram da raiz só é atualizado pelo FSEvents (~50 ms). Num programa do Code Mode que faz patch e logo busca pela raiz, `tracks_clean_file` pode descartar o arquivo recém-editado e a busca não acha o trecho novo.
- **Como (proposta):** usar o daemon ancestral (`existing_for_path(root)` ou o daemon do workspace já preparado) e filtrar os candidatos pelo prefixo do subdiretório. Nunca criar daemon a partir da raiz de uma busca.
- **Por quê:** acaba com aquecimentos repetidos (I/O, memória e watchers) e corrige um falso negativo real logo após edições.
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Conferido (`for_workspace(&canonical_root)` com a raiz da busca em `tools/search.rs`).
### 27. A árvore de arquivos é refeita por inteiro a cada evento, e as flags do FSEvents são ignoradas

- **Onde:** `project_index/fsevents.rs:110-145` (`_event_flags` descartado); `project_index/mod.rs:523` e `749` (`tree_dirty=true` até para modificação de arquivo existente); `mod.rs:691-703` (`ensure_tree`); `mod.rs:894-973` (`build_indexed_tree`, `WalkBuilder` serial, limite de 50 mil entradas).
- **Hoje (o problema):**
  - Qualquer edição faz a próxima busca, `list_dir`, glob (`workspace_files.rs:120`) ou `workspace_tree_digest` repetir o walk completo, recompilando os `.gitignore`.
  - Não há tratamento de `MustScanSubDirs`, `KernelDropped` nem `UserDropped`: quando o kernel descarta eventos, o trigram pode ficar obsoleto e `tracks_clean_file` descarta o arquivo da busca (falso negativo).
- **Como (proposta):**
  1. Ler as flags (`ItemCreated`, `ItemRemoved`, `ItemRenamed`, `ItemIsFile`, `ItemIsDir`):
     - só modificação de conteúdo: não mexer na árvore;
     - criação ou remoção de arquivo: inserção ou remoção pontual em `files`/`dirs`;
     - renomeação de diretório ou eventos perdidos: rebuild completo e `ready=false` no trigram até reaquecer.
  2. Em `notify_local_write`, não sujar a árvore quando o caminho já existe.
  3. No rebuild que sobrar, usar `WalkBuilder::build_parallel()`.
- **Por quê:** a maior parte das edições do agente modifica arquivos existentes; deixar de refazer o walk a cada uma tira dezenas a centenas de ms da próxima busca/listagem em repos médios, e corrige um falso negativo real.
- **Esforço · Risco · Confiança:** M · Médio (semântica de rename) · Alta no custo atual.
- **Verificação:** Auditor.

### 28. Motor de busca: walk completo mesmo com índice pronto, linha a linha, comparação ingênua e tudo serial

- **Onde:** `tools/search.rs:1293-1349` (com candidatos do índice, ainda chama `walk_search_entries` inteiro); `1490` (`read_until` copia cada linha, inclusive do slab via `SlabBytesReader`); `1512-1530` (com `context_lines>0`, `to_owned` + `Arc` por linha varrida, item O9 antigo); `1552-1566` e `1994-2012` (`bytes_contains` com `position` + memcmp, item O10 antigo); `1396-1662` todo serial.
- **Hoje (o problema):** mesmo quando o índice trigram já reduziu os candidatos a poucos arquivos, a busca percorre a árvore inteira; dentro de cada arquivo, cada linha é copiada e comparada byte a byte, e com contexto cada linha vira uma alocação.
- **Como (proposta):**
  1. Com o índice pronto e a árvore limpa, iterar só candidatos ∪ arquivos da árvore não indexados, filtrados por prefixo e glob, na ordem da árvore, sem walk.
  2. Procurar no buffer inteiro com `memchr::memmem::Finder` pré-construído por padrão (o `memchr` já está no `Cargo.lock` como dependência transitiva).
  3. Calcular o número da linha pelos `line_starts` do slab, ou contando `\n` só até o acerto.
  4. Materializar contexto só ao redor dos acertos.
  5. Ler e varrer em paralelo (`std::thread::scope`, 4–8 workers) com junção ordenada e corte no limite de acertos.
- **Por quê:** busca com índice cai de dezenas de ms (walk) para ~1 ms; sem índice, fica várias vezes mais rápida com SIMD e núcleos. A busca é das tools mais chamadas pelo agente.
- **Esforço · Risco · Confiança:** M/G · Médio (ordem e cobertura dos acertos; há muitos testes em `search.rs`) · Alta.
- **Verificação:** Auditor.

### 29. Trigram: aquecimento serial, dedup lento, falso negativo possível e snapshot gravado sob o lock

- **Onde:** `project_index/mod.rs:805-862` (warm serial: `metadata` + `fs::read` por arquivo); `trigram.rs:402-419` (`HashSet` com SipHash por janela de 3 bytes: ~2 milhões de inserções num arquivo de 2 MiB); `trigram.rs:414` (`MAX_UNIQUE_TRIGRAMS_PER_FILE` dá `break` sem marcar o documento como parcial); `mod.rs:777-779` e `792-794` (`save_snapshot` com `sync_all` dentro do write lock).
- **Hoje (o problema):**
  - **Correção:** um arquivo com 65 mil ou mais trigramas únicos (JSON ou JS minificado) é indexado só em parte. `tracks_clean_file` devolve `true` e a busca o descarta: falso negativo.
  - **Velocidade:** warm serial, dedup com hash criptograficamente resistente e caro, e I/O com `sync_all` segurando o lock que as buscas precisam.
- **Como (proposta):**
  1. Ao atingir o limite, não indexar o arquivo (`remove_path`), para ele ser varrido em disco.
  2. Dedup com bitset reutilizável de 2²⁴ bits, ou `Vec<u32>` + `sort_unstable` + `dedup`; FxHash (ou chave `u32` direta) nas postings.
  3. Aquecer em paralelo com junção no fim.
  4. Serializar o snapshot fora do lock (clone barato ou `mem::take` com troca).
- **Por quê:** corrige um falso negativo silencioso; warm 2–5× mais rápido; buscas deixam de esperar o fsync do snapshot.
- **Esforço · Risco · Confiança:** M · Baixo · Alta no falso negativo, média no ganho do warm.
- **Verificação:** Auditor.

### 30. workspace_tree_digest refaz o walk e um stat por arquivo a cada mudança de época

- **Onde:** `project_index/mod.rs:627-675`; chamado em `tools/validation_cache.rs:200` e `243`, antes e depois dos comandos de validação.
- **Hoje (o problema):** cada edição incrementa `fs_epoch` e o próximo `cargo test`/`check` paga um walk completo mais até 50 mil `metadata()` — duas vezes (consulta e gravação do recibo).
- **Como (proposta):** guardar `(len, mtime)` por arquivo na árvore (capturados no walk ou nos eventos) e manter um hash de multiconjunto comutativo (ex.: soma ou XOR de SHA por arquivo), atualizado em O(arquivos alterados).
- **Por quê:** o cache de recibos de validação existe justamente para acelerar o ciclo editar-testar; hoje o próprio cálculo da chave custa um walk completo em todo ciclo.
- **Esforço · Risco · Confiança:** M · Baixo · Média.
- **Verificação:** Auditor.

### 31. Desperdícios pequenos no caminho de leitura

- **Onde:**
  - `project_index/slab.rs:71-75` — SHA-256 imediato em todo `CachedFile::from_utf8`, inclusive quando o slab é carregado pela busca, que só precisa do texto.
  - `tools/read.rs:1112` — `text.contains(&0)` varre até 2 MiB a cada leitura servida do slab (o carregamento já verifica os primeiros 8 KiB).
  - `tools/read.rs:510` — `let _ = self.index_for(...)` clona o `ReadIndex` (até 4096 checkpoints) e descarta (item O12 antigo).
  - `project_index/mod.rs:529-536` — `notify_local_write` faz `bytes.to_vec()` e `text.to_owned()`: duas cópias do arquivo.
- **Como (proposta):** `sha256` em `OnceLock` (calculado só quando pedido); flag `has_nul` calculada uma vez no carregamento; função que só marca o uso do índice, sem clonar; reaproveitar o `Arc<str>`.
- **Por quê:** leituras quentes ficam mais baratas; somado, é CPU e memória poupadas em toda leitura.
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Auditor.

### 32. Polling de 5 ms nos pipes e no laço principal de processo

- **Onde:** `process.rs:21`, `597` (`park_timeout` de 5 ms) e `1000-1012` (`poll` de 5 ms por pipe, com 2 threads por processo, `964-973`).
- **Hoje (o problema):** cada processo ocioso (ex.: dev server em `shell_job`) gera ~600 acordadas por segundo, e a saída do comando chega até 5 ms depois do fim, porque `try_wait` roda por polling.
- **Como (proposta):** uma única thread com `poll` nos 2 pipes mais um self-pipe para cancelamento, com espera infinita; no macOS, `kqueue` com `EVFILT_PROC/NOTE_EXIT` para detectar o fim do processo sem polling. Windows mantém o caminho próprio.
- **Por quê:** CPU e bateria em ocioso (importante no Desktop aberto o dia todo) e até 5 ms a menos no fim de cada comando.
- **Esforço · Risco · Confiança:** M · Médio (caminhos separados por SO) · Alta no mecanismo, ganho pequeno.
- **Verificação:** Auditor.

### 33. Restos de auditorias antigas ainda no código

- **Onde:**
  - `tools/execution.rs:221-233`, `241-259`, `294`, `356`; `tools/list.rs:86`; `tools/search.rs:235` — `fit_count` renderiza o prefixo inteiro ~log₂(n) vezes para achar quantos registros cabem (item O6).
  - `tools/list.rs:265` — `entry.is_dir()` faz um stat por entrada a cada página (item O11).
- **Como (proposta):** somar os tamanhos dos registros e renderizar uma vez; guardar o `file_type` em `collect_directory` (`list.rs:302-317`), com atenção à semântica de symlink.
- **Por quê:** saídas grandes de list/search/execução deixam de ser renderizadas várias vezes.
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Auditor.

---

## 6. Code Mode, MCP e LSP

### 34. Em Auto, as chamadas MCP do Code Mode rodam uma por vez

- **Onde:** `runtime/codemode.rs:772-776` e `979-983` (Auto usa `CellProfile::McpSerial`), `runtime/codemode.rs:1042` (`McpSerial => (&[], mode.allows_mutation(), 1)`), `runtime/codemode.rs:45` (`AUTO_DESCRIPTION`: "Calls execute in order, one at a time"); scheduler em `runtime/codemode/dispatch.rs:152, 194`.
- **Hoje (o problema):** no modo Auto, `Promise.all([tools.call(...) × N])` vira N idas e voltas em sequência. O próprio scheduler já sabe tratar `Target::Mcp{read_only}` como `Concurrency::Shared`, e o perfil FullCode já roda chamadas só leitura em paralelo (`codemode.rs:152`). O limite 1 do `McpSerial` anula isso.
- **Como (proposta):**
  1. No `McpSerial`, usar `parallel_limit` maior que 1 (ex.: 4) para chamadas só leitura, mantendo as demais como `Exclusive` (o scheduler já faz essa separação).
  2. Ajustar a `AUTO_DESCRIPTION` para o modelo saber que chamadas só leitura correm em paralelo.
  3. O orçamento por chamada (`remaining_calls`) já é debitado em `start_ready_calls`, então o limite de chamadas continua valendo.
- **Por quê:** com N chamadas, a latência cai da soma para o máximo delas: 2–4× menos em lotes MCP de busca e consulta (ex.: várias páginas do chrome-devtools, várias consultas a um servidor de docs).
- **Esforço · Risco · Confiança:** P · Médio (servidores que marcam `readOnlyHint` sem serem só leitura de fato podem ter efeitos reordenados) · Alta.
- **Verificação:** Conferido (`McpSerial => (&[], …, 1)` em `codemode.rs:1042`).

### 35. Resposta MCP: até 4 cópias ou serializações completas por chamada

- **Onde:**
  - `mcp/manager.rs:118-140` (`get` devolve `entry.value.clone()`), `139-142` (`insert` faz `value.to_string().len()` só para medir), `987-989` (`insert(key, value.clone())`).
  - `runtime/codemode/calls.rs:808-842` (`redact_value` → `value.to_string()` → `Payload::McpJson` → `JSON.parse` no JS).
  - `runtime/codemode.rs:1505-1524` (`redact_value` remonta todo `Object` com `mem::take().into_iter().collect()` mesmo sem nenhum segredo).
  - `runtime/redaction.rs:19-33` (`redact_values` faz `input.to_owned()` mesmo quando não encontra nada).
- **Hoje (o problema):** numa chamada que vai para o cache, o fluxo é: `from_slice` → cópia profunda para o cache → `to_string` só para medir → árvore remontada e cada string copiada na redação → `to_string` de novo. Num acerto de cache, mais uma cópia profunda. A redação com N cópias já constava em `analysis_outputs/audit_runtime_session.md:1459` e segue só parcialmente resolvida.
- **Como (proposta):**
  1. Guardar `Arc<Value>` junto com o `Arc<str>` já serializado em `CachedMcpCall`; o campo `bytes` passa a ser o tamanho dessa string.
  2. Em `mcp_response`, serializar uma vez e testar os segredos direto na string (`contains`, cobrindo também a forma escapada em JSON). Só se houver ocorrência, chamar `redact_value` e serializar de novo.
  3. `redact_values` devolve `Cow<str>`; `redact_value` só mexe no `Object` quando alguma chave muda.
- **Por quê:** remove 2–3 passadas O(tamanho) e milhares de alocações por resposta. Em respostas grandes (screenshot em base64, dump de DOM, centenas de KB) são milissegundos de CPU e alguns MB de pico por chamada.
- **Esforço · Risco · Confiança:** P/M · Baixo, se o caminho de redação continuar exato · Alta.
- **Verificação:** Auditor.

### 36. O índice BM25 do searchTools é refeito a cada busca

- **Onde:** `mcp/manager/discovery.rs:495-514` (`rank_sources`), `mcp/search.rs:126-147` (`tool_search_document`), `mcp/search.rs:174-243` (`rank`).
- **Hoje (o problema):** a cada `searchTools` ou `search_tools_*`, para cada tool visível o código percorre o schema, monta o documento (até 32 KiB) e **anexa as `instructions` do servidor em cada documento**. Depois tokeniza e aplica stemming em tudo e monta um `HashMap` por documento. Custo O(tools × (schema + instruções)) por busca.
- **Como (proposta):** guardar em cache, por `(server, generation)`, as contagens de termos já tokenizadas, os comprimentos e o df; invalidar em `bump()` ou `set_status(Ready)`. As instruções do servidor viram um campo separado, indexado uma vez por servidor.
- **Por quê:** com 5 servidores de 50 tools e instruções de alguns KB, são centenas de KB tokenizados por chamada, que caem para quase zero. O efeito é maior em programas que fazem vários `searchTools`.
- **Esforço · Risco · Confiança:** M · Baixo · Alta.
- **Verificação:** Auditor.

### 37. Transporte MCP stdio: 3 threads por servidor e writer acordando a cada 50 ms

- **Onde:** `mcp/stdio.rs:584-593` (`spawn_writer`, `spawn_reader`, `spawn_stderr_reader`), `mcp/stdio.rs:883` (`outbound_rx.recv_timeout(Duration::from_millis(50))` em loop só para checar `close.closed`), `920-927` (`to_vec` + dois `write_all` + `flush` sem buffer), `953` (chunk de leitura de 8 KiB).
- **Hoje (o problema):** cada servidor ocioso acorda 20 vezes por segundo, para sempre. Cada mensagem custa duas syscalls de escrita. Uma resposta de 1 MiB custa ~128 leituras.
- **Como (proposta):**
  1. Trocar por `recv()` bloqueante; o fechamento (`close_once`) manda uma `OutboundMessage::Close` ou derruba o sender.
  2. Serializar com `to_writer` num `Vec` reaproveitado já com o `\n`, e fazer um só `write_all`.
  3. Subir o chunk de leitura para 64 KiB.
  4. (Opcional, maior) migrar para `tokio::process` com tasks no lugar de threads.
- **Por quê:** zera despertares de CPU e energia em ocioso (relevante no Desktop, que fica aberto o dia todo) e corta syscalls por mensagem.
- **Esforço · Risco · Confiança:** P (polling e buffer), G (tokio) · Baixo/Médio (o fechamento tem testes extensos a partir de `stdio.rs:1193`) · Alta.
- **Verificação:** Conferido (`recv_timeout(Duration::from_millis(50))` no writer).

### 38. O log MCP abre o arquivo a cada linha, às vezes dentro do executor async

- **Onde:** `mcp/client.rs:200-203` (`notifications/message` chama `log.write`), `mcp/client.rs:307-341` (`OpenOptions::open(...)` por linha, mais `secret_source()` com sort por linha); no HTTP roda dentro de `dispatch_inbound` async (`mcp/http.rs:375`).
- **Hoje (o problema):** é o item O18 da auditoria `2026-11-13-AUDITORIA-20-AGENTES-BUGS-OTIMIZACOES.md:309`, que continua sem implementação.
- **Como (proposta):** manter um `File` aberto atrás do mutex `size`, reabrindo só na rotação; calcular a lista de segredos uma vez por conjunto `secrets` (com versão); no HTTP, mandar a gravação para `spawn_blocking` ou para um canal.
- **Por quê:** servidores que logam muito (ex.: chrome-devtools) deixam de fazer open/close por linha e deixam de bloquear o runtime async.
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Auditor.

### 39. Um cliente HTTP novo por conexão MCP HTTP

- **Onde:** `mcp/http.rs` linhas 752-756: o builder do cliente reqwest é chamado dentro de `HttpConnection::new`, que roda em cada `connect_once_cancellable` (`mcp/manager.rs:1557`).
- **Hoje (o problema):** cada conexão ou reconexão monta uma configuração rustls nova e um pool vazio. Paga TCP e TLS completos de novo, e servidores no mesmo host não compartilham conexões HTTP/2.
- **Como (proposta):** um cliente estático compartilhado (`LazyLock`) sem seguir redirects, clonado em cada conexão. Headers e auth já são aplicados por requisição (`with_common_headers`, `send_authed`) e o timeout vem de `until_deadline`, então nada depende do builder por servidor. Conferir isso antes de trocar.
- **Por quê:** cada reconexão economiza 1 RTT de TCP, 1–2 RTT de TLS e alguns ms de montagem de configuração.
- **Esforço · Risco · Confiança:** P · Baixo · Média.
- **Verificação:** Conferido (builder dentro de `HttpConnection::new`, linha 752).

### 40. Ponte do Code Mode: argumentos interpretados no worker e copiados de novo

- **Onde:** `runtime/codemode/engine.rs:1237-1268` (os argumentos crus são convertidos com `serde_json::from_str` dentro do worker do QuickJS e enviados em `Request::Call` junto com `raw_arguments`); `runtime/codemode/calls.rs:183-189` (`prepare_invocation_value` recebe `arguments.clone()`, e os argumentos também ficam guardados em `Target::Native`).
- **Hoje (o problema):** o argumento sai do JavaScript já serializado (`raw_arguments`), passa por `serde_json::from_str` ainda no worker do QuickJS, dentro do orçamento de CPU do programa, e é enviado duas vezes na `Request::Call` (`arguments` e `raw_arguments`). Depois, `prepare_invocation_value` recebe `arguments.clone()`, e o valor também fica guardado em `Target::Native`. Para um `write` com até 1 MiB de conteúdo, são 3 cópias.
- **Como (proposta):**
  1. Mandar só `raw_arguments` e fazer o parse no host, em `admit_call`. A checagem de tamanho continua no worker.
  2. Em `native_target`, mover `arguments` em vez de clonar e guardar só o necessário para o journal, que já usa `compact_journal_arguments`.
- **Por quê:** um `Promise.all` com 12 writes ou patches grandes deixa de travar o worker do programa e de copiar vários MB.
- **Esforço · Risco · Confiança:** P/M · Baixo · Média.
- **Verificação:** Auditor.

### 41. LSP: o corpo é serializado duas vezes e enviado em duas escritas

- **Onde:** `slim-lsp/src/instance.rs` linhas 629-660 (didOpen e didChange montados como `Value`, com o texto do arquivo copiado para uma String nova) e `slim-lsp/src/transport.rs` linhas 1105-1128 (corpo serializado para bytes, depois uma escrita para o header e outra para o corpo, sem buffer).
- **Hoje (o problema):** cada didOpen ou didChange completo (quando o patch incremental não se aplica) copia o arquivo 3 vezes (String, Value, bytes) e faz 2 syscalls de escrita.
- **Como (proposta):**
  1. Serializar a struct direto num Vec que já começa com o header de tamanho (Content-Length), ou montar header e corpo num único buffer.
  2. Fazer uma única escrita por mensagem.
  3. Para isso, `send_notification` passa a aceitar qualquer tipo serializável, em vez de um `Value` pronto.
- **Por quê:** menos memória e CPU em arquivos grandes (MBs) a cada edição sincronizada com o servidor de linguagem. Ganho moderado.
- **Esforço · Risco · Confiança:** M · Baixo · Média.
- **Verificação:** Auditor.

### 42. readMany, outlineMany e grepIndex criam threads de SO a cada chamada

- **Onde:** `runtime/codemode/dispatch.rs:1286-1310`, `:1430-1440` e `:1598-1602` (`std::thread::scope` com até 4 `scope.spawn`).
- **Hoje (o problema):** cada chamada com 4 ou mais misses de cache cria e encerra 4 threads de SO, o que custa de dezenas a centenas de µs, em cima de uma thread que já veio de `spawn_blocking`.
- **Como (proposta):** reaproveitar um pool pequeno e estático de workers, no mesmo padrão `LazyLock` + `Condvar` já usado em `runtime/codemode/engine.rs:92-107` para os workers do motor.
- **Por quê:** ganho pequeno, que só aparece com muitas chamadas curtas servidas do cache (slab).
- **Esforço · Risco · Confiança:** P · Baixo · Baixa–Média (sem medição).
- **Verificação:** Auditor.


---

## 7. Slim Desktop

### 43. A persistência regrava a conversa inteira a cada mudança

- **Onde:** `app/src/store.rs:443-446` (`session_mut` soma 1 em `rev` a cada chamada), `store.rs:960-980` (`save_sharded`), `app/src/app/widgets.rs:2417-2418` (`SAVE_EVERY` 1,5 s, `SAVE_EVERY_RUNNING` 15 s).
- **Hoje (o problema):**
  - Qualquer `session_mut` muda `rev`, inclusive mudanças pequenas como `unread=false` (`app/src/app/run.rs:325`).
  - Com `rev` diferente, `save_sharded` serializa a `Session` inteira, com todas as mensagens e saídas de ferramenta (até 20 KB cada), e regrava `sessions/<id>.json`.
  - Cada salvamento ainda faz um `s_path.exists()` por sessão e sempre regrava o cabeçalho `state.json`.
- **Como (proposta):**
  1. Separar cada sessão em `meta.json` (pequeno) e `messages.jsonl` (só acréscimo).
  2. No `Saver`, guardar por sessão `(len_salvo, assinatura_da_última_msg)`. Se o começo da lista não mudou, acrescentar só as mensagens novas e reescrever a última linha (`set_len` + escrita).
  3. Regravar tudo só quando o começo mudar (rewind ou edição).
  4. Trocar o `exists()` por um `HashSet` de arquivos já gravados.
  5. Pular o cabeçalho quando o hash de projetos e configurações não mudou.
- **Por quê:** numa conversa de 5 MB com o agente rodando, hoje são ~5 MB serializados e gravados a cada 15 s. Com a proposta, só o que mudou (alguns KB), e somem centenas de `stat` por salvamento com muitas conversas.
- **Esforço · Risco · Confiança:** M · Médio (muda o formato em disco; exige migração, e o `load` já trata v1 para v2) · Alta.
- **Verificação:** Conferido (`session_mut` em `store.rs:443-446`; `save_sharded` em `store.rs:966-973`).

### 44. O shader de fundo roda em resolução cheia a 30 fps enquanto o agente trabalha

- **Onde:** `app/src/backdrop/mod.rs:343-345` (estado `Working` chama `note_activity_at` em todo frame), `mod.rs:567-571` (`request_repaint_after(ANIM_FRAME)`, 33 ms), `app/src/backdrop/shader.rs:388-397` (desenha em `viewport_in_pixels`).
- **Hoje (o problema):** o descanso depois de 20 s parado nunca chega enquanto o agente trabalha. A cada 33 ms o egui refaz o frame inteiro (transcript e painéis) e o shader roda em tela cheia em Retina 2x.
- **Como (proposta):**
  1. Desenhar o shader num FBO a ½ ou ⅓ da resolução, guardado entre frames e recriado só no resize, esticado com filtro linear.
  2. Com `Working` e sem input do usuário, baixar para ~10–15 fps, ou deixar o tempo de descanso valer também enquanto o agente trabalha.
- **Por quê:** a ½ resolução são ~4× menos execuções do fragment shader. Baixar o ritmo corta pela metade ou mais os frames de CPU em jobs longos sem streaming (testes, builds). Só afeta quem escolheu um fundo com shader; o padrão `classic` não usa shader.
- **Esforço · Risco · Confiança:** P–M · Baixo–Médio (só GL) · Alta.
- **Verificação:** Conferido (`backdrop/mod.rs:343-345` e `567-571`).

### 45. find_stable_md_split relê a resposta inteira a cada frame de streaming

- **Onde:** `app/src/app/transcript.rs:799-811` (chamada) e `app/src/app/widgets.rs:7865-7880` (`find_stable_md_split`).
- **Hoje (o problema):** a função percorre o `body` inteiro, linha a linha, a cada frame, embora `state.stable_bytes` já guarde até onde a resposta está estável.
- **Como (proposta):** começar a busca em `state.stable_bytes` com `in_code=false` (o ponto de corte estável fica sempre fora de bloco de código, por construção) e devolver `max(split_relativo + stable_bytes, stable_bytes)`.
- **Por quê:** o custo por frame cai de O(n) para O(Δ) em respostas longas (20–100 KB).
- **Esforço · Risco · Confiança:** P · Muito baixo (já há teste em `app/src/app/tests.rs:2107` que compara com o parse completo) · Alta.
- **Verificação:** Conferido.

### 46. TurnLayout::sync percorre a conversa inteira a cada evento

- **Onde:** `app/src/app.rs:867-960`.
- **Hoje (o problema):** quando `rev` ou `len` muda, o que acontece a cada `pump` com deltas, o código percorre todas as mensagens para recalcular segmentos e assinaturas, até 60 vezes por segundo.
- **Como (proposta):** quando `msgs.len() >= self.len` e os segmentos anteriores continuam válidos, reprocessar só a partir do `start` do último segmento.
  Para mudanças no meio da conversa, criar `Session::dirty_from: usize`, um piso atualizado por quem altera mensagens antigas (rewind, edição); varredura completa só quando ele for menor que o último `start`.
- **Por quê:** a varredura passa a acompanhar só o tamanho do último turno, não as milhares de mensagens da conversa.
- **Esforço · Risco · Confiança:** M · Médio (garantir o `dirty_from` em todos os pontos de edição) · Média.
- **Verificação:** Auditor.

### 47. work_group recalcula os grupos de passos a cada frame

- **Onde:** `app/src/app/steps.rs:285-324`; `hidden_steps_summary` em `app/src/app/widgets.rs:5545`.
- **Hoje (o problema):** a cada frame o código monta `hidden_mask: Vec<bool>` e `single_files: Vec<Option<String>>` (clonando strings de `facts()`), roda `smart_step_groups` sobre todos os passos e `hidden_steps_summary` sobre os escondidos. O turno ao vivo é sempre desenhado.
- **Como (proposta):** guardar em `tcache` com a chave `(sid, start, steps.len(), sig)`, usando o `TurnSeg.sig` já calculado; valor = `(groups, hidden_summary, single_files)`.
- **Por quê:** num turno com mais de 300 ferramentas durante o streaming, tira trabalho O(passos) com alocações de cada frame.
- **Esforço · Risco · Confiança:** P · Baixo · Média.
- **Verificação:** Auditor.

### 48. Na partida, as sessões são lidas e parseadas uma por vez

- **Onde:** `app/src/store.rs:885-905` (loop de `fs::read` + `serde_json::from_slice`); a leitura já roda em paralelo com o shell de login (`app/src/main.rs:112-132`).
- **Hoje (o problema):** um único loop lê e desserializa cada `sessions/<id>.json`, com todas as mensagens, em série. Com centenas de sessões e dezenas de MB, é a parte mais longa da partida quando passa do tempo do shell.
- **Como (proposta):** dividir `session_ids` em blocos com `std::thread::scope`, conforme `available_parallelism`, mantendo a ordem. Mais ambicioso: carregar sob demanda as mensagens das sessões arquivadas.
- **Por quê:** a etapa fica perto de N vezes mais rápida, conforme o número de núcleos.
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Conferido (loop serial em `store.rs:893-901`).

### 49. A prévia de PNG é decodificada na thread da tela

- **Onde:** `app/src/app/ws.rs:428-441` (recarga conferida a cada 1 s), `ws.rs:1015-1036` (`open_preview`), `app/src/app/widgets.rs:1851-1885`.
- **Hoje (o problema):** `decode_png` decodifica o quadro inteiro (até 8 MB) e só depois reduz pegando um pixel a cada `step`, tudo dentro do frame da UI. Isso se repete sempre que o agente regrava o arquivo.
- **Como (proposta):** decodificar num `BgSlot`, como `load_diff` já faz (`ws.rs:1008`). O `load_texture` fica no `poll`, e a prévia anterior continua visível até a nova chegar.
- **Por quê:** acaba com travadas de dezenas a centenas de ms por imagem grande, por exemplo screenshots que o agente regrava.
- **Esforço · Risco · Confiança:** P · Baixo · Alta.
- **Verificação:** Auditor.

### 50. Árvore de arquivos do Desktop: invalidação total e ordenação que aloca

- **Onde:** `app/src/app/ws.rs:48-55`, `ws.rs:747-772`, `app/src/workspace.rs:53-57`.
- **Hoje (o problema):** qualquer avanço de `fs_epoch` limpa todo o `dir_cache`, e todas as pastas abertas são listadas de novo na thread da tela (com `read_dir` como alternativa). A ordenação chama `to_lowercase()` duas vezes por comparação.
- **Como (proposta):**
  1. `sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()))`.
  2. Se o daemon expuser os caminhos alterados, invalidar só essas pastas (não verifiquei se a API oferece isso).
- **Por quê:** menos trabalho na thread da tela a cada evento de arquivo enquanto o agente edita com várias pastas abertas.
- **Esforço · Risco · Confiança:** P · Baixo · Média (ordenação), baixa (invalidação seletiva).
- **Verificação:** Auditor.

### 51. A aba de dados do swarm serializa JSON por linha visível a cada frame

- **Onde:** `app/src/app/swarm_panel/graph.rs:955` e `graph.rs:984-994`.
- **Hoje (o problema):** cada linha visível roda `serde_json::to_string(entry)` e também `to_string_pretty(entry)` para o tooltip, de forma antecipada (antes de `on_hover_text`), mesmo sem o mouse em cima.
- **Como (proposta):** gerar o tooltip só no hover (`on_hover_ui` com closure) e guardar em cache as linhas compactas por índice num `Vec<Rc<str>>` que só cresce, já que o quadro só recebe acréscimos.
- **Por quê:** tira ~2×30 serializações por frame com a aba aberta.
- **Esforço · Risco · Confiança:** P · Muito baixo · Alta.
- **Verificação:** Auditor.

### 52. store.session(id) e project(id) fazem busca linear

- **Onde:** `app/src/store.rs:434-447`.
- **Hoje (o problema):** `iter().find` em `Vec<Arc<Session>>` e em `Vec<Project>`; há cerca de 100 chamadas no app, várias por frame (por exemplo 19 em `app/src/app/run.rs`).
- **Como (proposta):** um índice `HashMap<u64, usize>` reconstruído em `add_session`, `remove_session` e `load`, fora do serde.
- **Por quê:** ganho pequeno, que só aparece com muitas centenas de sessões.
- **Esforço · Risco · Confiança:** P · Baixo · Média.
- **Verificação:** Conferido (`store.rs:434-447`).


---

## 8. Validação recomendada e riscos

### 8.1 Medições antes de implementar

1. **Checkpoint por prompt (item 1):** cronometrar `capture_turn_checkpoint` num repo grande (ex.: monorepo TS) e no repo do Slim, com e sem `.slim/` no gitignore.
2. **Edição (itens 23, 24, 27):** cronometrar `notify_local_write` depois de um patch num repo grande, e contar quantas vezes o grafo de imports é reconstruído por patch.
3. **Saída de shell (item 25):** rodar `yes | head -c 50M` como shell job e medir MB/s antes e depois.
4. **Prepare do request (itens 7, 8):** rodar o bench `bench/gauge-prepare-cost` em **release** (os números atuais são de build dev).
5. **Rede (itens 9, 11):** logar `response.version()` e comparar `headers_ms` com `first_semantic_ms` na telemetria de cada provider.
6. **Journal (item 15):** contar fsyncs por turno e medir o tempo entre o fim do stream e a primeira tool.
7. **Interface do Desktop (itens 43–52):** medir o tempo de frame do egui com uma resposta longa em lista numerada ou tabela, e numa sessão com milhares de mensagens e passos.

### 8.2 Testes de equivalência obrigatórios

- **Prepare do request (7, 8, 10, 13):** os bytes enviados precisam ser idênticos aos do caminho atual, para não quebrar o prompt cache.
- **Markdown em streaming (45):** o resultado precisa ser igual ao do parse completo; já existe um teste que compara os dois (`app/src/app/tests.rs:2107`).
- **Índice e busca (23, 26–29):** mesmos resultados de busca e de importadores antes e depois (há teste em `project_index/graph.rs:1496` e muitos em `tools/search.rs`).
- **Redação de segredos (25, 35, 38):** manter os testes de redação existentes (`runtime/shell_jobs.rs:1647` e `:1941`) e cobrir a forma escapada em JSON.
- **Durabilidade (2, 15, 19, 43):** testes de crash/replay do journal e de migração do formato em disco.

### 8.3 Riscos por grupo

- **Formato em disco e durabilidade (2, 19, 43):** mexem na garantia de sessão durável; exigem migração e impressão digital que detecte escrita externa.
- **Concorrência (1, 17, 34):** mudam a ordem de efeitos; manter barreira antes da primeira mutação (1), allowlist estrita de shell (17) e `Exclusive` para MCP que não seja só leitura (34).
- **Dependem do servidor (3, 11, 14):** precisam de validação contra o servidor real; o router do Devin pode exigir reavaliação a cada request e a compressão do request pode não ser aceita.
- **Cache em disco do MCP (4):** pode anunciar uma ferramenta já removida; o `call` falha com erro claro, e a chave precisa invalidar quando o spec mudar.
- **Compactação especulativa (18):** custa tokens extras quando o resumo não é usado.
- **Estimativas:** nenhum ganho deste relatório foi medido; trate os números como ordem de grandeza e confirme com as medições da seção 8.1 antes de priorizar.
