# Status das 52 oportunidades de performance do Slim Desktop

**Data:** 2026-11-25
**Relatório de origem:** [`2026-11-25-RELATORIO-PERFORMANCE-52-OPORTUNIDADES-DESKTOP.md`](2026-11-25-RELATORIO-PERFORMANCE-52-OPORTUNIDADES-DESKTOP.md). Lá estão "Onde/Hoje/Como/Por quê" de cada item; este arquivo só registra o que já foi feito e o que falta.
**Estado do código:** nada commitado. O binário com tudo isso está publicado em `~/.local/bin/slim` (via `./refresh-slim.sh --keep`).

## Resumo

| Situação | Quantidade | Itens |
|---|---|---|
| Implementado | 23 | 1–15, 22, 24, 26, 33, 34, 37, 39, 45 |
| Não começado | 29 | 16–21, 23, 25, 27–32, 35, 36, 38, 40–44, 46–52 |

Dos 23 implementados, 2 têm partes que ainda valem a pena (seção 2), 5 têm partes descartadas com motivo (seção 3) e 4 dependem de validação contra o servidor real (seção 4).

---

## 1. Não começados (29), em ordem de prioridade por categoria

Critério: ganho para o Desktop × frequência do custo ÷ esforço e risco; correção de resultado errado sobe na lista. Nenhum ganho foi medido.

### Ferramentas (8)
| # | Item | Por que nessa posição | Esforço · Risco |
|---|---|---|---|
| 1 | **23** Índice de imports quadrático | Ainda roda em todo patch (o 24 só tirou a segunda reconstrução, a do eco); ms a segundos em repo grande | M · Baixo |
| 2 | **25** Saída de shell quadrática sob lock global | Limita `cargo test`/`npm` a poucos MB/s e trava os outros jobs | M · Médio |
| 3 | **29** Trigram | Parte 1 (pequena) corrige falso negativo silencioso em arquivos minificados | M (P na parte 1) · Baixo |
| 4 | **27** Árvore refeita a cada evento | Walk completo após toda edição; corrige falso negativo quando o FSEvents descarta eventos | M · Médio |
| 5 | **28** Motor de busca serial | Ganho grande na tool mais chamada; fica mais barato depois do 27 | M–G · Médio |
| 6 | **31** Desperdícios no caminho de leitura | Acertos pequenos e seguros em toda leitura | P · Baixo |
| 7 | **30** `workspace_tree_digest` | Só pesa no ciclo editar–validar | M · Baixo |
| 8 | **32** Polling de 5 ms | CPU ociosa; ganho pequeno por comando, código por SO | M · Médio |

### Loop e orquestração (6)
| # | Item | Por que nessa posição | Esforço · Risco |
|---|---|---|---|
| 1 | **16** Subagentes com caches frios | Top 10; também corrige o pai lendo cache velho após escrita de filho | P–M · Baixo–Médio |
| 2 | **18** Compactação especulativa restrita | Tira 5–30 s do caminho crítico no limiar; custa tokens se o resumo não for usado | P · Médio |
| 3 | **20** Artefatos gravados duas vezes | ~4 SHA-256 a menos por output grande | P · Baixo |
| 4 | **17** Shell só leitura em série | Batches de inspeção levam o tempo do mais lento; allowlist estrita | M · Médio |
| 5 | **19** Validador O(n²) e cópias | Cresce com a sessão; mexe em durabilidade (começar pela parte 1) | M–G · Médio |
| 6 | **21** Fila de eventos cheia bloqueia o worker | Só quando a UI atrasa, mas aí trava stream e outras sessões | M · Baixo |

### Code Mode, MCP e LSP (6)
| # | Item | Por que nessa posição | Esforço · Risco |
|---|---|---|---|
| 1 | **35** Até 4 cópias por resposta MCP | Pesa em screenshots/DOM do chrome-devtools | P–M · Baixo |
| 2 | **38** Log MCP abre o arquivo por linha | Pequeno; servidores verbosos bloqueiam o runtime async | P · Baixo |
| 3 | **36** BM25 refeito a cada `searchTools` | Centenas de KB tokenizados por busca | M · Baixo |
| 4 | **40** Ponte JS parseia e copia argumentos | Só com writes/patches grandes em `Promise.all` | P–M · Baixo |
| 5 | **41** LSP serializa duas vezes | Ganho moderado em arquivos grandes | M · Baixo |
| 6 | **42** Threads por `readMany`/`grepIndex` | µs, sem medição | P · Baixo |

### Interface do Desktop (9)
| # | Item | Por que nessa posição | Esforço · Risco |
|---|---|---|---|
| 1 | **43** Persistência regrava a conversa inteira | Maior I/O do app (~5 MB a cada 15 s em sessão grande); muda formato em disco | M · Médio |
| 2 | **49** PNG decodificado na thread da tela | Travadas visíveis de dezenas a centenas de ms | P · Baixo |
| 3 | **48** Partida lê sessões em série | Partida perto de N× mais rápida (N = núcleos) | P · Baixo |
| 4 | **44** Shader a resolução cheia e 30 fps | Grande ganho, mas só com fundo de shader | P–M · Baixo–Médio |
| 5 | **47** Grupos de passos por frame | Cache simples para turnos com muitas tools | P · Baixo |
| 6 | **46** `TurnLayout::sync` percorre tudo | Ganho alto em sessão longa; exige `dirty_from` em toda edição | M · Médio |
| 7 | **51** Aba de dados do swarm | Só com a aba aberta | P · Muito baixo |
| 8 | **50** Árvore de arquivos e ordenação | Ordenação trivial; invalidação seletiva depende do daemon | P · Baixo |
| 9 | **52** Busca linear de `session(id)` | Só com centenas de sessões | P · Baixo |

**Próximo bloco sugerido:** 23, 25, 16 e o resto do 10 (seção 2).

---

## 2. Partes pendentes que ainda valem a pena

| Item | O que falta | Por que ficou |
|---|---|---|
| **10** | Montar o corpo delta do xAI por fatias de bytes, sem parse | Dependia dos offsets do item 7, que agora existem (`EncodedLayout`). Ficou barato. |
| **24** | Passar os bytes escritos também no `write` e no patch de vários arquivos | O `write` pode converter para CRLF e o receipt não guarda o texto final; no patch multiarquivo só o primeiro tem `synced_text`. Ganho pequeno (arquivo ainda no cache de página). |

## 3. Partes descartadas, com motivo

| Item | Parte | Motivo |
|---|---|---|
| **1** | Pular o checkpoint em modo sem escrita | Não dá para provar que o modo impede toda mutação (shell da allowlist, MCP com `readOnlyHint` declarado pelo servidor). A captura já não atrasa o primeiro token. |
| **2** | Manter o `JsonlRepo` aberto entre turnos; `Arc` no lugar de `to_vec` | Prenderia o lock e bloquearia `--resume` de outro processo; o `Arc` só mudaria o momento da cópia. A impressão digital dá o mesmo ganho. |
| **3** | Disparar o AssignModel durante as tools | Desnecessário: a entrada do router não muda durante as tools e o turno seguinte usa o memo. |
| **5** | Preflight em outra thread; `OAuthService` global | O preflight já roda na thread própria do host; um `OAuthService` global seria derrubado pelo `shutdown` de cada motor (ficou só o cliente HTTP compartilhado). |
| **7** | Cache de fragmentos por mensagem (parte 2) | Marcadores de cache mudam a cada turno e o `settle_thinking_blocks` reescreve mensagens antigas; não havia como garantir por teste a estabilidade do prompt cache. É a única parte grande descartada. |
| **12** | Remover a duplicação `ReasoningDelta` + `ThinkingBlock` | Cada evento tem um consumidor diferente (tela e replay). |
| **37** | Migrar o stdio MCP para tokio | O polling de 50 ms já acabou; threads paradas não gastam CPU. |

## 4. Dependem de validação contra o servidor real

| Item | O que validar |
|---|---|
| **3** | Se o router do Devin aceita reaproveitar a atribuição de modelo dentro do run. |
| **9** | Quais providers negociam HTTP/1.1 (a versão agora vai no fato `provider.call.v1`). |
| **11** | Se o primeiro evento chega depois do prefill em cada provider (seguidores podem esperar até 2,5 s). |
| **14** | Quais servidores aceitam corpo comprimido. Desligado por padrão; para testar: `SLIM_REQUEST_COMPRESSION=gzip:<provider>` (ou `zstd`). Recusa 400/415 reenvia sem compressão e memoriza a origem. |

---

## 5. O que foi implementado (23)

| Item | Resumo do que mudou |
|---|---|
| 1 | Índice git sombra persistente por projeto, `.slim` excluído no próprio `add`, sem polling de 15 ms, `repo_root` em cache, `file_backup` reaproveita hash por (tamanho, mtime); captura em paralelo com o stream, gravada antes da primeira tool. |
| 2 | Impressão digital do arquivo (dev/inode, tamanho, mtime, ctime, último registro) evita reparse da sessão; histórico do turno anterior é estendido em vez de reconstruído. |
| 3 | Memo do AssignModel do Devin por (cascade, router, hash do prompt), expirando pelo `exp` do JWT e limpo em qualquer erro. |
| 4 | Catálogo MCP em disco (`~/.slim/cache/mcp`, sem segredos); primeiro turno não espera servidor com catálogo salvo; lista real substitui a salva. |
| 5 | Code intelligence não é montado em duplicidade; cliente HTTP do OAuth compartilhado. |
| 6 | Cache L4: captura para no primeiro evento inelegível, consulta pulada após 3 respostas inelegíveis, SQLite fora do worker, prune espaçado. |
| 7 | Corpo serializado numa passada só com layout por item; prepare acima de 256 KiB fora do worker. Bench dev: 1 MiB de ~65 para ~44 ms; 256 KiB de ~19 para ~14 ms. |
| 8 | Ajustes (modelo, effort, teto, recuperação, compactação) editam só os campos do topo e reaproveitam os bytes do histórico. |
| 9 | Dreno limitado (50 ms, 64 KiB) em HTTP/1.x após término antecipado; versão HTTP na telemetria. |
| 10 | Lock do delta xAI solto antes do parse/encode; sem clone dos itens do delta. |
| 11 | Seguidores do swarm liberados no primeiro evento do stream, não nos headers. |
| 12 | Buffer SSE mantém capacidade; redactor com `&mut Vec`; parse redundante do input de tool removido; caminho tipado para os deltas quentes (Anthropic, Chat, Codex) com fallback idêntico. |
| 13 | `full_body` como `Bytes`; envelope Connect do Devin montado no mesmo buffer; `encode_tools` memoizado. |
| 14 | Compressão do request opt-in (gzip/zstd, HTTP e Connect), com fallback em recusa. |
| 15 | `begin_tools` em `journal_io`; fsync completo só em batch com mutação; uma barreira por batch de leitura; `provider.call.v1` sem sync. |
| 22 | `BudgetMeter` incremental no lugar de `usage_since` por turno. |
| 24 | Write/patch não zeram mais slab, code_intel e índices; eco do FSEvents suprimido; cache do Code Mode invalidado só pelos caminhos escritos (log no daemon); patch de um arquivo passa os bytes direto. |
| 26 | Busca em subdiretório usa o daemon do workspace. |
| 33 | `fit_count` sem re-render em `list`/`execution`; `list` guarda o tipo de entrada. |
| 34 | Code Mode em Auto: MCP só leitura em paralelo (até 4), demais exclusivas. |
| 37 | Writer stdio sem polling, uma escrita por mensagem, leitura em 64 KiB. |
| 39 | Cliente HTTP MCP compartilhado. |
| 45 | `find_stable_md_split` só relê a partir do último corte estável. |

---

## 6. Pendências de operação

- **Medição:** só o item 7 foi medido (bench dev). Faltam as medições da seção 8.1 do relatório, principalmente o checkpoint num repo grande (1) e, quando implementados, `notify_local_write` (23) e `yes | head -c 50M` (25).
- **Commit:** nenhuma mudança commitada (~49 arquivos em `~/Slim` e 3 no app: `app/src/app/transcript.rs`, `widgets.rs`, `tests.rs`).
- **Falhas que não vêm destas mudanças:**
  - `crates/slim-cli/tests/provider_cli.rs` não compila (falta o caso `ProviderKind::AntigravityCli`, dos commits do Antigravity);
  - `session_branch_v2::branch_compaction_summarizes_the_latest_instruction_before_the_cut` falha também num checkout limpo do HEAD.
- **Suíte completa:** não rodada; só testes focados dos módulos alterados.
