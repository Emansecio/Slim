# DESIGN-SLIM-TUI: histórico de checkpoints

### 1.1 Checkpoint de implementação atual

> **Nota:** esta seção 1.1 é um log histórico de checkpoints. Para validar o estado visual vigente da TUI, gere e inspecione os PNGs de `cargo test -p slim-tui --test visual_snapshots -- --ignored --test-threads 1`.

Edição e preferências (2026-09-22, prioridades A1–A4 da revisão Pi): o composer
oferece desfazer/refazer limitado a 64 passos/8 MiB, agrupamento da digitação e
colagens atômicas; envio/limpeza descartam o histórico. Ctrl+Z desfaz,
Ctrl+Shift+Z refaz e Ctrl+Y mantém cópia. Ctrl+setas e Ctrl+Backspace/Delete
navegam/apagam palavras com segmentação Unicode, preservando modais e chips.
Seleção de modelo, esforço e Normal/Fast vale somente para a sessão;
`/model --default` salva explicitamente a seleção atual, quando ociosa.
Esse contrato substitui a persistência automática descrita nos checkpoints antigos.

Na TUI, falha recuperável sem saída semântica, ferramenta emitida ou shell job
em execução pode pausar a execução após esgotar tentativas automáticas. `/retry` autoriza uma nova chamada
com o mesmo histórico, sem reenviar prompt ou ferramentas concluídas. A espera
é cancelável, respeita Retry-After e não reinicia os budgets de ferramentas/turnos.
Falhas permanentes, limites, saída parcial e retomada após reinício continuam nos
fluxos existentes. O comando não garante ausência de cobrança remota. Headless
continua encerrando com erro; não aguarda entrada interativa.

Ferramentas nativas (12/09/2026): o término de shell também entrega fatos
tipados de processo. A prévia distingue código de saída, timeout, cancelamento
e bytes descartados de uma validação da tarefa. Atualizar essa prévia sem um
novo handle mantém os detalhes de saída já registrados no inspector. Avisos
de admissão permanecem no resultado mostrado ao modelo, inclusive após corte
de contexto e reaproveitamento de evidência. Não há mudança de layout, timer
ou política de frames. [Contrato e validação do checkout](reference/CLI-AND-RUNTIME.md#admissão-e-resultados-nativos).

Confiabilidade e recuperação do turno (2026-09-06), nove correções revistas,
implementadas e verificadas sequencialmente:

1. Texto parcial e resultados confirmados do lote corrente são preservados em
   erro/cancelamento, inclusive quando um artefato não pode ser gravado.
2. O timeout do processo cobre pipes herdados e a tentativa de encerramento tem
   prazo. Falha em confirmar descendentes no Windows retorna incerteza explícita.
3. Todo usa fatos `task.v1` persistidos junto do turno e restaurados no runtime e
   na TUI; novo prompt e retomada não reinicializam silenciosamente a lista.
4. HTTP conserva status e `Retry-After` em segundos/data, com espera acumulada de
   até 30 s e cancelamento; prazo remoto acima do orçamento não dispara retry cedo.
5. JSON de tool inválido em lote completo com identidade conhecida recebe até duas
   oportunidades de correção, sem executar os integrantes do lote rejeitado.
6. Compactação em primeiro plano repete falhas transitórias seguras até duas vezes;
   erro permanente/resumo inválido preserva a conversa original.
7. Paradas por limites, repetição de falha, truncamento e erro do finalizador têm
   diagnóstico local persistente. A causa de transporte preserva a fase conhecida.
8. `--headless --recover PATH --abandon-pending` registra a decisão explícita de
   abandono e efeitos não verificados; não executa/reverte ferramentas. Retomada
   normal continua bloqueando pendências. Fases incompletas de logs externos não
   são convertidas em resultados presumidos; recuperação respeita o lock existente.
9. Fechamento inesperado dos canais TUI retorna erro; o chamador observa falha da
   thread. `Shutdown` explícito continua encerrando normalmente.

Limites: fixtures HTTP locais e subprocessos, sem provider comercial nem console
físico. Encerramento de todo descendente órfão no Windows não é garantido; a falha
é devolvida explicitamente. Não há replay automático nem declaração de tarefa
concluída em uma recuperação de estado incerto.

Gate desta entrega: `refresh-slim.ps1 -Test` / `cargo test --workspace`, Cargo
Offline, **1211 passed / 0 failed / 3 ignored / 74 suítes / 0 warnings**, EXIT=0
sem `--skip`. Um ignorado é o ConPTY físico; dois são fixtures auxiliares
executadas indiretamente pelo teste de pipes herdados. Clippy core/CLI/TUI
`--all-targets -- -D warnings` e diff-check verdes. Fmt global mantém diferenças
preexistentes; formatter aplicado aos fontes alterados sem formatar o App inteiro.
`OK: Slim slim 0.1.0 implantado em C:\Users\User\bin\Slim.exe (build de 09/06/2026 06:39:39)`.
Target/PATH: 15.143.936 bytes, SHA-256 `0D1CC3690B410B0DA945629AC11DC39569D1244683929E7A51216322F90C52E1`.
`--version` e `--help` instalados: EXIT=0; a opção `--abandon-pending` está presente.
Uma fixture HTTP preexistente apresentou ConnectionReset 10054 em execução
intermediária; passou isolada e no gate completo sem alteração da assertion.

Histórico anterior — Retomada após cancelamento (2026-09-06): o leitor da fila aceita `Aborted` de uma
operação manual já conhecida, sem criar item na fila ou candidato a replay.
Abort sem identidade anterior continua inválido; regras das operações enfileiradas
permanecem ativas. A regressão reproduziu exatamente `unknown durable queue operation`
no `/resume`; após a correção, seleção e render mostram a resposta final anterior e
o texto parcial salvo. A fixture de continuação com ferramentas também confere as
duas respostas finais no frame. Restauração não emite comandos nem altera a sessão.
Não houve alteração do arquivo da conversa do usuário ou validação em console físico.
Evidência histórica dessa correção está no tracker; o gate e o build atuais estão acima.

Falha silenciosa e recuperação do provider (2026-09-06): `provider_error` agora
publica `RunFailed`, mantém um bloco de erro após o toast e salva a razão com
segredos removidos junto do histórico de ferramentas. Conclusão normal sem texto
de resposta nem chamada de ferramenta é erro, inclusive quando só houve reasoning.
O loop repete apenas a requisição que falhou, até duas vezes por execução, para
conexão segura, HTTP 429/500/502/503/504 ou EOF sem marcador terminal antes de
resposta/ferramenta. Esperas de 250/500 ms aceitam cancelamento, preservam resultados
anteriores e consomem o orçamento de turnos. Erro permanente, saída parcial,
cancelamento, filtro e parada por orçamento não forçam continuação. Sete regressões
locais cobrem persistência, proteção de segredo, resultado vazio, limite, cancelamento
e ferramentas sem replay. Fixtures antigas de sucesso vazio passam a emitir resposta
válida; a fixture CLI confere o conteúdo da leitura no request seguinte.
O registro antigo não permite recuperar a causa exata da falha; não houve chamada
comercial nem validação em console físico neste slice. Na TUI, o bloco de
`RunFailed` conserva a causa e pede uma nova mensagem na mesma conversa.
`/resume` abre outra sessão do diretório; não recupera essa falha.

Recuperação de provider (2026-09-09): o loop ainda limita a duas novas tentativas
por execução e não reenvia um request que já emitiu ferramenta. Passa a retentar
timeout/interrupção de transporte mesmo com entrega incerta no HTTP, HTTP 408, e
stream incompleto depois de texto parcial (o parcial é preservado e o modelo
continua a partir dele). `Retry-After` acima do orçamento de espera (60 s
acumulados, canceláveis) é limitado ao restante — não aborta o retry nem espera
uma hora. 401/403, cota/gasto estruturados, cancelamento e JSON de tool inválido
continuam terminais. O HTTP continua marcando timeout pós-envio como
`safe_to_retry: false` para o ledger durável.
`refresh-slim.ps1 -Test`: **1190 passed / 0 failed / 1 ignored / 74 suítes / 0 warnings**,
EXIT=0 e `OK:`. Clippy core/CLI all-targets com `-D warnings`, rustfmt e diff-check
verdes. Build instalado 2026-09-06 04:16:18, 14.755.840 bytes; SHA-256 idêntico
ao target/release: `B8345005E0F83A07F42D5841B7E26DD0FED60244589092358EAE8514A5A19674`.

Simplificação da tela principal (2026-09-06, solicitada pelo usuário): transcript
usa toda a largura quando nenhum inspector foi aberto por atalho; o painel Run
não aparece automaticamente. Cabeçalho mantém identidade e contexto compacto;
ActivityRail concentra fase/tempo, sem repetir estado ou contadores de tools.
Totais de entrada/saída e velocidade ficam em Diagnostics (Ctrl+G), sem ↑/↓ no
footer. Todo concluído/cancelado recolhe para uma row e Ctrl+T expande os itens.
No checkout de 2026-09-07, ao receber `RunCompleted` com Todo pendente, em andamento ou bloqueado, a TUI
acrescenta um bloco de sistema com a contagem de pendências. A execução termina
normalmente, a lista mantém seus estados e um terminal repetido não duplica o
aviso. O bloco permanece no transcript; não dispara continuação automática.
Prévia de falha parcial de todo mostra a rejeição; shell sem sucesso inclui a
primeira linha disponível de stderr, ou stdout, mantendo o output integral nos
detalhes. Validação por TestBackend e regressões de projeção; console físico
não foi exercitado nesta mudança.
Gate desse slice visual: `refresh-slim.ps1 -Test` executou `cargo test --workspace` com Cargo
em modo offline: 1183 passed / 0 failed / 1 ignored / 74 suítes / 0 warnings.
Clippy TUI/CLI all-targets com `-D warnings`, rustfmt dos arquivos alterados e
`git diff --check` passaram. A primeira cópia foi bloqueada pelo Slim aberto;
após o usuário fechar a sessão, `refresh-slim.ps1` imprimiu `OK:`. Build instalado
2026-09-06 03:34:14, 14.725.120 bytes, SHA-256 igual ao target/release:
`F2D51787534389F1CFA7EE1860DAEBC2A6C646A9574910BE03C8381E5C86297A`.
Não houve nova chamada comercial nessa atualização visual.

OpenCode Go / Muse (2026-09-06): Muse Spark 1.2 e 1.3 Contributor usam
`/responses`, conforme a [tabela oficial](https://opencode.ai/docs/go/#endpoints),
em vez de Chat Completions. O Slim oferece low, medium, high e xhigh para ambos;
o nível escolhido vai em `reasoning.effort`. Regressões reproduziram a rota
anterior e a rejeição local de xhigh; validam ferramentas/histórico, compactação,
eventos Responses e opções de esforço entregues ao seletor TUI.
Após autorização, dois testes sintéticos no Go real com Muse 1.3/xhigh
(debug e executável instalado) responderam `OK`, exit 0, sem o HTTP 500.
Isso verifica conectividade/resposta simples; tarefas completas não foram exercitadas.
Gate: 1180 passed / 0 failed / 1 ignored / 74 suítes / 0 compiler warnings
(`cargo test --offline --locked --workspace`, EXIT=0). Clippy de slim-core e
slim-cli `--all-targets -- -D warnings` verde. `refresh-slim.ps1` concluiu com
`OK:` em 2026-09-06; build 02:26:15, 14.745.088 bytes, SHA-256 idêntico no
release e PATH. [Identificação do executável instalado](../release/README.md).

Paginação de read (2026-09-06): registra o início da próxima página antes do
lookahead e incorpora esse checkpoint ao índice limitado existente. A regressão
da segunda página caiu de 4303 para 2211 bytes consumidos pelo leitor, mantendo
saída e digest completos; cobre Unicode, LF/CRLF e EOF sem quebra de linha.
Workspace: 1178 passed / 0 failed / 1 ignored / 74 suítes / 0 compiler warnings;
`cargo test --offline --locked --workspace` e Clippy de slim-core
`--all-targets -- -D warnings`, EXIT=0. Sem refresh/deploy ou medição de latência/tokens.

Cache (2026-09-06): evidências de arquivo conferem identidade, tamanho e mtime
pelo handle aberto; substituição com tamanho/mtime iguais invalida a entrada.
Cursor de busca sem snapshot exige reinício explícito, sem reaplicar o offset
a resultados novos. Deduplicação consulta o conteúdo integral no histórico ativo,
inclusive em retomadas; compactação só permite omissão se o original permanecer.
Quatro regressões novas e fixtures existentes ampliadas cobrem esses contratos.
Workspace: 1177 passed / 0 failed / 1 ignored / 74 suítes / 0 compiler warnings
(`cargo test --offline --locked --workspace`, EXIT=0). Clippy de slim-core
`--all-targets -- -D warnings` verde. Sem refresh/deploy ou
provider comercial; economia total de tokens e latência não medidas.

LSP (2026-09-06): truncamento usa o mesmo iterador para coletar o prefixo e
observar um caractere adicional; elimina contagem integral sem mudar a saída.
Um teste novo cobre vazio, limite zero/exato, excesso e Unicode. Workspace:
1173 passed / 0 failed / 1 ignored / 74 suítes / 0 compiler warnings; Clippy
slim-lsp `--all-targets -- -D warnings` verde. Sem refresh/deploy ou benchmark.

LSP (2026-09-06): `read_capped` limita o próprio I/O a tamanho máximo + 1 byte,
rejeitando excesso sem ler o restante quando o arquivo cresce após o stat.
Regressão determinística: limite 8, consumo anterior 4096, consumo corrigido 9.
Dois testes novos cobrem excesso, limite exato, UTF-8, CRLF e falha de leitura.
Gate desse slice: 1172 passed / 0 failed / 1 ignored / 74 suítes, sem compiler warnings;
Clippy slim-lsp `--all-targets -- -D warnings` verde. Sem refresh/deploy.

LSP (2026-09-05): sete sugestões reconfirmadas por regressões e implementadas
sequencialmente, com revisão antes da próxima: escrita/cancelamento/exit bounded,
diagnósticos ausentes ou sem versão não conclusivos, desativação individual e
caminho configurado respeitados, parsing de null separado de resposta inválida,
definição sem coordenadas fabricadas, cortes explícitos e recência do cache.
Gate local: `cargo test --offline --locked --workspace`, 1170 passed / 0 failed /
1 ignored / 74 suítes; Clippy dos crates slim-lsp/core/cli com `-D warnings` verde.
Sem refresh/deploy, provider comercial ou validação com rust-analyzer real.

Isolamento de fixtures (2026-09-05): criação exclusiva em `native_tool_recovery`
e `session_continuation`, com novo sufixo em colisão. Regressão reproduziu remoção
cruzada com timestamp idêntico e passou após a correção. Gate em paralelo: 1151
passed / 0 failed / 1 ignored / 74 suítes, 16,04 s incluindo compilação; três
repetições da suíte afetada com 16 threads também verdes. Clippy e refresh verdes.

Histórico visual de ferramentas (2026-09-05): `/resume` e a abertura com sessão
restauram os blocos salvos completos, recolhidos e identificados como `history`.
Enter mostra argumentos/resultados persistidos, sem executar ações. Identidades
visuais incluem o batch para separar IDs reutilizados. Não se infere sucesso ou
duração a partir do texto salvo. Testes cobrem a bridge, continuação, correlação e
renderização fullscreen em 44/100 colunas; console físico não foi exercitado.

Continuação com ferramentas (2026-09-05): `--session` cria v2; `--resume` e a
bridge TUI restauram chamadas/resultados correlacionados e executam novos turnos
com os modos/orçamentos atuais, raiz salva e novas guardas de leitura. O registro
do turno independe da compactação ativa; checkpoints não podem separar chamadas
e resultados. Interrupção ambígua permanece bloqueada sem replay automático.
Validação com HTTP local, processos CLI separados e bridge TUI; sem provider
real ou console físico. [Uso e limites](reference/CLI-AND-RUNTIME.md#contratos-implementados-no-headless).

Leitura de 200 linhas, patch atômico/CRLF e shell com argumentos literais. Conclusões Responses mantêm index/call_id. Write anuncia path/content e exige leitura completa recente para arquivos existentes; guarda explícita continua aceita pela API. Processos filhos recebem stdio Python UTF-8 por padrão, preservando override. Prompt v1.7 orienta parsers/serializers para dados estruturados. A bateria anterior v1.7 aprovou 48/48 pares: Luna -3,53% e DeepSeek -7,68% tokens no agregado, com 14/24 vitórias em cada modelo. A economia ampla continua não demonstrada.

Contexto inicial equilibrado e prazos HTTP (2026-09-05): raiz antes das subpastas, até 8 caminhos por diretório não raiz, profundidade 3, mesmos limites de bytes/orçamento/ignore. TCP/TLS usa connect; upload/cabeçalhos usam idle/first_semantic, com cancelamento e wall preservados. A bateria do novo hash terminou com 32/32 pares e 64/64 braços aprovados: Luna -10,76% tokens e DeepSeek -21,31%, com vantagem em 6/8 e 7/8 cenários, respectivamente. Os oráculos passaram integralmente; a vantagem em qualquer provider/tarefa permanece não demonstrada. [Evidência](../bench/luna-live/README.md#contexto-equilibrado-e-prazos-http). A meta ampla permanece aberta.

Gate atual do checkout: **1211 passed / 0 failed / 3 ignored / 74 suítes / 0 compiler warnings**.

Ciclo adicional de economia encerrado (2026-09-05): leitura numerada opcional
descartada, com +11,63% tokens no Luna e +27,18% no DeepSeek nos pares completos.
Contrato anterior restaurado e gate acima revalidado. Conversa durável excluída
da comparação pelo bloqueio de ferramentas no resume headless vigente naquela bateria; interrupções
permanecem registradas. Resultados (`../bench/economy-next/numbered/README.md#resultado-final`, artefato local n?o versionado).

Economia nativa (2026-09-05): read sem prefixos, overwrite condicionado aos bytes
observados em leitura completa, patch em lote atômico e catálogo LSP por workspace.
Thinking DeepSeek V4 ativado quando solicitado, com estado de continuação preservado
e isolado por modelo/credencial/endpoint. A vantagem ampla em tokens depende da
bateria correspondente ao hash instalado; [evidência e limites](../bench/luna-live/README.md#economia-transversal--prefixo-compartilhado).

Streaming Chat (2026-09-05): fragmentos com `id:null` preservam a identidade
anterior pelo índice, como fragmentos com ID omitido. Falha reproduzida em
OpenCode Go/DeepSeek e em HTTP localhost; guards de conflito e argumentos
continuam ativos. [Captura e validação](../bench/luna-live/README.md#deepseekopencode-go-falha-real-de-streaming).

Economia compartilhada (2026-09-05): prompt e descrições de ferramentas
consolidados; `todo` anuncia uma forma canônica em lote, preservando no parser
as chamadas já aceitas. Limites, conteúdo de arquivos, histórico, esforço e
validações não foram reduzidos. [Medições e andamento](../bench/luna-live/README.md#economia-transversal--prefixo-compartilhado).

Tarefas nativas (2026-09-05): `todo` preserva IDs e status inicial no parser,
ledger e bridge. Respostas devolvem o estado real; falhas parciais também
emitem `TodoChanged`. Testes cobrem retomada da bridge com registros antigos
e novos; retomada completa de conversa/TUI não foi validada por este slice.
[Defeito, correção e limites](../bench/luna-live/README.md#correção-dos-ids-e-status-de-todo).

Recuperação nativa (2026-09-05): write com path/content e guarda da leitura completa,
API de precondição explícita preservada, shell PowerShell ou argumentos literais,
erros acionáveis de arquivo ausente e artefatos criados sob demanda. O fluxo
compartilhado agrupa leituras e evita revisão opcional após validação suficiente.
Responses preserva argumentos opcionais; GPT conhecido recebe verbosidade baixa,
sem reduzir effort/velocidade. [Benchmark, causas e limites](../bench/luna-live/README.md#correções-e-validação-ampliada).

Codex/Astra (2026-09-05): `gpt-6-astra`/`astra` integra catálogo, picker,
CLI e limites de contexto/saída. O picker expõe low/medium/high/xhigh/max e
Tab alterna Normal/Fast antes de Enter aplicar à sessão; Esc cancela.
Desde 2026-09-22, `/model --default` é a ação explícita de persistência.
Fast envia `service_tier: "priority"` apenas ao Codex. Ultra não é exposto
para Astra, pois este cliente não implementa a orquestração Codex correspondente.
[Uso, contrato oficial e limites de validação](reference/CLI-AND-RUNTIME.md).

Revisão de economia nativa (2026-09-04): `list` retorna paths relativos ao workspace,
busca compartilha a legenda dos padrões na própria página somente quando menor e
não duplica o terminador LF. Layout, schemas, budgets, esforço e protocolos preservados.
Gate histórico e deploy dessa revisão estão no relatório:
[Diagnóstico, medições e limites](../analysis_outputs/REVISAO-ECONOMIA-TOKENS-NATIVA-SLIM.md).

Quick wins de agilidade nativa (2026-09-04): patch aceita trechos LF de leitura
em CRLF uniforme, informa arquivo/linha e devolve localizações na ambiguidade.
Schemas explicam precondições; sem alteração visual. [Gate histórico, evidência e limites](../analysis_outputs/QUICK-WINS-AGILIDADE-NATIVA-SLIM.md).

Otimização de testes/build (2026-09-04): fixtures de budget atendem a finalização
sem tools e testes TUI em memória compartilham um executável. Dois casos exclusivos
da biblioteca padrão foram removidos; regressões das cinco etapas preservadas.
O gate próprio, incluindo a regressão concorrente do composer, consta no relatório.
A otimização não altera produção/perfis Cargo; os ajustes
concorrentes de contraste/composer foram preservados. [Medições, autoria e limites](../analysis_outputs/OTIMIZACAO-TESTES-E-BUILD-SLIM.md).

Etapa 5 do harness (2026-09-04): configuração chega aos adapters ClinePass/Command
Code/Anthropic, aliases Codex são canonicalizados e escolha explícita inválida
não vira fallback silencioso. Compactação preserva contrato de esforço/saída;
cache de catálogo Codex separa conta/endpoint; Go/xAI validam capacidades existentes.
Sem mudança visual ou de preferência pessoal. [Evidência e síntese das cinco etapas](../analysis_outputs/HARNESS-SLIM-ETAPA-5.md).

Etapa 4 do harness (2026-09-04): transporte compartilhado encerra Responses/Messages
no término nativo, preserva usage observado em falhas e classifica timeouts pós-envio
como inseguros para retry. Parsing SSE evita revarrer prefixos; cancelamento já pronto
precede o envio. Sem mudança de layout. [Evidência local e limites](../analysis_outputs/HARNESS-SLIM-ETAPA-4.md).

Etapa 3 do harness (2026-09-04): contexto preserva argumentos de tools,
pedido recente e instruções já fornecidas; checkpoint único e artefato do
texto removido na compactação. Reasoning Responses opaco é conservado dentro
da mesma instância de adapter, sem entrar na UI; retomada durável continua
textual. Sem mudança visual. [Evidência e limites](../analysis_outputs/HARNESS-SLIM-ETAPA-3.md).

Correção tok/s (2026-09-04): a taxa final de cada request usa a duração observada
pelo runtime desde o primeiro evento semântico, sem relógios de consumo da UI.
Ausência de usage final usa a estimativa existente com prefixo `~`; ausência de
tempo válido oculta a taxa. Não é uma medição instantânea de decode do servidor.
[Reprodução e validação](../analysis_outputs/HARNESS-SLIM-ETAPA-1.md#correção-posterior--indicador-toks).

Etapa 2 do harness (2026-09-04): status real do shell; orçamento preserva o
prefixo do lote; histórico completo antes da parada; repetição respeita progresso,
fronteiras voláteis e compactação; cancelamento prevalece na finalização.
Sem mudança visual. [Evidência e continuidade](../analysis_outputs/HARNESS-SLIM-ETAPA-2.md).

Etapa 1 de simplicidade interna (2026-09-04): streaming mantém o `AppHandle`
no runtime durante o await; CLI/resume compartilham a gestão do LSP temporário;
a TUI recebe o `ToolLoopLimits` existente diretamente. Layout e contratos públicos
preservados. [Decisões e evidência](../analysis_outputs/HARNESS-SLIM-ETAPA-1.md).

Revisão visual (2026-09-04): metadados com maior contraste; sessão neutra;
ActivityRail sem contadores zerados nem atalho de cancelamento duplicado;
nome de modelo abreviado por células; outputs expandidos em texto secundário;
ANSI16 diferencia aviso/erro e clareia texto cromático. O host publica o modo
inicial via `ModeChanged` após `WorkspaceChanged`, antes de auth/modelo; flags
como `--read-only` deixam de aparecer como Auto no composer. Scheduling, caches,
harness e protocolos preservados. [Relatório e limites da observação por PTY](../analysis_outputs/REVISAO-VISUAL-TUI-SLIM.md).

Esta seção separa o **contrato-alvo** do que existe hoje. As demais seções
continuam normativas: um tipo, helper ou arquivo presente não significa que o
milestone correspondente passou seu gate.

| Área | Estado atual | Confirmado | Falta para o gate |
|---|---|---|---|
| M0 — contratos/testkit | **Quase completo** | `UiEvent`/`UiCommand` ampliados (Tool*/Input/Question tipados), `AppState` único com `FrameClock`/`ActivityState`, reducer como única rota de mutação, effects executados pelo runtime, blocos User/Assistant/Thinking/Tool/System/Error/Activity/QueuedUser, `RevisionSet` de 6 campos, IDs monotônicos, `MemorySurface` + frames determinísticos + proptest | `SurfaceBackend` trait compartilhada, variantes Plan/Compaction/Custom, sequences explícitas por stream |
| M1 — fullscreen Windows | **Fatia ampla; gate físico pendente** | TerminalGuard RAII + UTF-8/VT flags com restore exato inclusive se raw-mode falhar, alternate screen/raw mode/paste/cursor oculto, mouse capability-gated, composer adaptativo de 1–5 rows com cursor grapheme-safe, edição Left/Right/Home/End/Delete/Backspace e quebra visual sem alterar o payload (prompt ASCII `>`; §15.3), ActivityRail, scrollback navegável com pin/live-edge/unseen, paleta §21.3 estratificada em truecolor/256/16/no-color, layout de emergência, golden matrix via TestBackend; ContextRail removida por W2 e SessionRail conversacional reintroduzida no Slice 5 | PTY/ConPTY E2E físico (teste escrito, `#[ignore]`, requer console real) e validação manual Windows Terminal + alternativo |
| M2 — integração/performance | **Integração central + pipeline essencial** | bridge tipada com control lane imediata 256 + stream lane causal/lossless 1024; runtime drena lotes máximos de 32/1.024, rearma o wake ao esgotar o budget e bloqueia em console+wake+deadline visual, sem polling ocioso; `FrameClock` deriva do tempo monotônico; coalescer lossless no runtime real; SSE compartilhado preserva UTF-8 entre chunks, catálogos/OAuth/sessões têm leitura bruta bounded, tool blocks com lifecycle completo/agregação e progresso shell 1 Hz; captura shell bounded preserva início+fim por stream (8 KiB no consumidor nativo; APIs públicas brutas preservadas) com descarte exato, e a barreira global preserva início+fim do resultado `shell` antes dos adapters; lifecycle de reasoning no Responses, deadline pré-semântico independente de heartbeat, HeightIndex + WrapCache bounded generation/instance-keyed + render virtualizado (alturas 16.384 com chave `(cache_identity, content_generation, width, layout_kind)`; corpos byte-weighted 4.096 entradas/32 MiB global/128 KiB por entrada conectados ao markdown estável antes dos overlays dinâmicos, G236/G335), Todo dock por eventos do loop (`todo` + `TodoChanged`), cancelamento provider/shell/OAuth, usage, modos, modelo/effort; bench misto ~5 MiB com nearest-rank p95 ≤16 ms; capability bridge no agent loop (Todo + dispatcher `skill` lazy) | ParseCache/LayoutCache dedicados, métricas §26 expostas |
| M3 — experiência completa | **Fatia ampla; gate final pendente** | overlays login/modelo/effort integrados, picker agrupado com filtro/viewport/Home/End, command palette Ctrl+P, Markdown com code rail e diff semântico, motion por `FrameClock` concentrado em atividade/caret, ActivityRail por fase/tempo, welcome estática, reduced motion, usage/contexto vivos, page-fill/anchor/scrollbar, inspectors Changes/Activity/Session/Diagnostics responsivos, busca Ctrl+F, cópia Unicode Ctrl+Y, `/image PATH` com chips e content blocks reais, footer sem métricas fictícias e headless answer-first; golden/fault/property tests via TestBackend | gate PTY/ConPTY físico, Plan/Goal completos na TUI, métricas §26 exportadas, resync por snapshot e matriz final de estados de domínio |

#### O que já funciona end-to-end

- entrada fullscreen normal, inclusive sem credencial;
- saída por Ctrl+C restaura o terminal com mouse habilitado ou no padrão desabilitado;
- `/login`, `/logout` e seleção de modelo/effort para os providers suportados;
- prompt do composer até provider, agent loop e tools reais;
- `ask_question` em runs TUI comuns Auto/ReadOnly: opções estruturadas, navegação
  por setas/números, alternativa `Outro...`, resposta livre e continuação no
  mesmo agent loop; pergunta pendente renderiza um painel dockado acima do
  composer (quebra por palavra, atalhos do próprio modo, sem chrome Y/N);
  o bloco inline permanece o registro no transcript; headless e Plan não
  anunciam a tool; resume TUI anuncia no turno novo (sem replay de pergunta
  persistida);
- primeiro delta SSE publicado antes do término da resposta;
- resume inicial transporta um único `SessionPreflight` até a abertura durável,
  preservando a comparação TOCTOU sem repetir leitura/parse do JSONL;
- fronteiras duráveis do provider persistem prefixo e sufixo em `append_batch`,
  com uma única sincronização física por lote;
- estimativa fixa de input deriva uma vez do request serializado completo, sem
  dupla contagem das tools;
- `PreparedProviderRequest` é o contrato único entre adapter, accounting,
  prompt/response cache e transporte: URL, headers, body final serializado,
  componentes, estimativa e fingerprints são preparados uma vez; o envio toma
  posse exatamente desses bytes. O preflight estrutural dos adapters internos
  decide compactação sem construir um request descartável; adapters externos
  sem limite declarado preparam uma vez e reutilizam o artefato. Segredos de
  headers, userinfo e query ficam fora de logs e fingerprints; cache e prompt
  routing usam um escopo opaco, com domínios disjuntos para adapters internos e
  externos;
- lotes mistos de ferramentas são divididos em segmentos causais contíguos:
  somente `SnapshotRead` usa a concorrência limitada existente; qualquer outro
  efeito é uma barreira sequencial. Cada segmento recebe preflight/commit próprio,
  sem antecipar reads posteriores a uma mutation e preservando a ordem do provider;
- batches read-only publicam conclusão na ordem real das execuções, mantendo a
  ordem original dos resultados enviados ao modelo;
- outputs grandes são materializados fora dos workers Tokio, com concorrência
  bounded 4 para artefatos independentes; a TUI toma posse do conteúdo bounded
  sem clonar o `String` integral;
- lifecycle básico de run/tool, resposta final e usage projetados para a TUI;
- troca `Auto → Read-only → Plan → Code → Auto` no boundary de modo; o esforço salvo
  continua visível no rodapé;
  Plan na TUI executa o loop com read/list/search (sem write/shell/`ask_question`);
  headless `--plan` continua `approval_required` / exit 10;
  em Code, a célula `codemode` aparece como "Executando/Executou programa"
  (alvo: primeira instrução do código, pulando comentários `//` e `/* ... */`),
  `Enter` mostra o código-fonte do programa antes da saída e cada chamada interna vira uma row do
  mesmo batch, com o verbo e o alvo da tool chamada (`slim.read` como
  "Leu …", `mcp.servidor.tool` como `mcp`) e o diff de `write`/`patch`;
  concluído, o lote colapsa em `✓ 1 programa, N leituras, …` (o programa
  primeiro) e Enter abre as rows; na retomada (`--resume`), as rows dos passos
  internos são reconstruídas a partir de `codemode.call.v1`;
- cancelamento encerra request ativo e processo shell iniciado pelo run;
- shutdown explícito com restore RAII como fallback;
- transcript navegável: live edge segue o fim, setas/PageUp pinnam, End volta,
  contador de unseen na operational bar;
- tool blocks tipados com glyph de lifecycle, preview limitado e agregação
  `✓ N tools · nome ×N, ... · duração` para batches concluídos;
  falha/cancelamento em row própria;
- command palette (Ctrl+P) filtrando slash commands com Enter para executar;
- tela de boas-vindas estática em eixo central: `SLIM` neutro, estado de conexão
  provider-aware e um único hint contextual; verde aparece somente no dot
  conectado ou no comando `/login`; compacto, `NO_COLOR` e reduced motion
  preservam a mesma hierarquia sem scheduler próprio;
- footer Grok-style responsivo (W8, 2026-08-22): ActivityRail transitória
  imediatamente acima do composer; box completo insetado em uma célula em todo
  tamanho suportado; label `model (effort) · mode`; atalhos reais à esquerda e
  SessionRail conversacional no topo quando cabe; contexto/tokens retornam ao
  footer quando ela oculta; sem row vazia entre box e footer;
- paradas por budget (`tool_limit` / `turn_limit`): mensagem humanizada em bloco
  `System` colapsado (não toast efêmero); `max_turns` e as tool calls são
  ilimitados por padrão (o run termina na resposta do provider, no orçamento de
  tempo ou nos guards de falta de progresso); quando configurados
  (`SLIM_MAX_TURNS` / `max_turns` em `slim.toml`, cap 1024) `turn_limit` inclui o
  teto `(N/N)`;
  `max_read_tool_calls` e `max_mutating_tool_calls` são
  caps **por turn** (batch) quando configurados, não acumulados no run — com
  ambos configurados, exploração 1-tool/turn encontra
  `max_turns` primeiro; um batch paralelo acima do cap ainda aborta em
  `tool_limit`; ActivityRail mostra `turn N/M · reads n/m · edits n/m` quando
  largura ≥ 72, omite contadores zerados e inclui somente os que cabem
  (`reads`/`edits` deste turn); aviso one-shot ao cruzar 80% dos
  turns do run e 80% do batch deste turn; resume durável respeita os limites
  configurados e só usa a mensagem de orçamento zero quando os caps são 0/0;
- OpenCode Go integrado como provider lógico próprio: 25 modelos documentados,
  roteamento explícito por Chat Completions/Responses/Messages, chave por
  env/auth file, login TUI mascarado, `/models` com atualização background e
  cache/fallback bounded; seleção aplica contexto, output, reasoning e imagem
  sem heurística;
- fila de prompts durante run ativo (G244, §7.4): Enter/Alt+Enter enquanto o
  run trabalha enfileira o rascunho como bloco `QueuedUser` FIFO visível
  (`queued[i] texto`); cada fronteira de turno (run terminal aceito) drena um
  prompt por vez de volta ao provider; Ctrl+L abre o overlay de modelo e
  Ctrl+T alterna o Todo dock (§17.2); palette (Ctrl+P) e paste nunca sobem
  sobre modal (login/model/effort) — teclas-gate G250; draft >1 MiB é
  reportado, não descartado (G245); indicador multiline do composer conta a
  projeção exibida (paste tokenizado = 1 row) e usa linha-atual/total (G246,
  §15.3); modelo configurado é validado por provider (G248) e `/model <id>`
  textual funciona com ClinePass e Command Code (G249/G263);
- Command Code (`--provider command-code`, env `COMMANDCODE_API_KEY`/`CMD_API_KEY`)
  e ClinePass (`--provider clinepass`) detectam modelos via `GET …/models`
  (catálogo ao vivo como fonte da verdade; bundle só como fallback offline);
  Claude no Command Code usa `/messages`, o restante `/chat/completions`;
- Open Design (`--provider open-design`, env `OPEN_DESIGN_API_KEY`) lê o
  catálogo autenticado `GET /v1/models` com budgets de contexto/saída (§7.8);
- Slim Durable Harness v2, Etapas 7–10 concluídas: queue bounded/FIFO/dedup,
  cancelamento durável, resume headless/TUI com fence/`PendingRun`, snapshot/
  watch/hooks/telemetria bounded e capability bridge durável para Skill/MCP
  selecionado/child/Todo/Plan/Goal; restore não reexecuta efeitos;
- Streaming/Thinking/Tools Slices 1–8: boundaries causais de Thinking e
  Assistant, fase `AwaitingProvider`, expansão inline, tools por batch/call ID
  com argumentos/duração/output paginado, requests de input/approval/question tipadas
  (G252: setas de `ask_question` estruturado vão ao reducer; `Outro...` alcançável;
  G253–G255 CLI: `--headless` lê stdin piped, `slim.toml` do projeto vence o global,
  Codex headless exige JWT `chatgpt_account_id`),
  coalescer temporal persistente de 16 ms e fila core→projector interruptível
  de 1.024 eventos. O normalizador infere `ThinkingStarted/Ended` para adapters
  que expõem apenas deltas; OpenAI Codex solicita `reasoning.summary=auto` e a
  TUI apresenta somente esse resumo público, nunca reasoning interno bruto.
  N1–N3 (2026-08-25): headless usa `oauth` do `auth.json`;
  o loop Auto anuncia `todo` e um dispatcher `skill` (sem catálogo no schema);
  `TodoChanged` abre o dock. Skills Slim em `%USERPROFILE%/.slim/skills`
  (override `cwd/.slim/skills`) só carregam com `list`/`name`; roots compatíveis
  `cwd/.claude/skills`, `cwd/.agents/skills` e `~/.agents/skills` são descobertas.
  Motion (2026-08-25, histórico; o pulso do composer e o spinner `◒◓◑◐` foram
  substituídos, ver §1.2): palette/slash agrupam `session` e `runtime`; `/mode`
  cicla o modo.
  Retoque visual (2026-08-25): user band `user_prompt_bg` inclusive no label;
  labels de papel usam capitalização consistente (`You`, `Slim`, `Thinking`);
  queued muted; grupo de tools com `Enter details` se couber; glyphs ASCII
  (`+ ~ o x >`) no `NO_COLOR` sem reflow. Sem drawer, crate ou superfície nova.
  Transcript Grok-like (2026-08-27, G318; revisado 2026-08-29, G360–G364):
  user band sem rail `│` e com uma row vazia depois do prompt; thinking
  completo colapsado em uma row muted (`Thought`), enquanto thinking em
  streaming mostra uma cauda muted de até duas rows físicas, calculada somente
  sobre os 256 grafemas finais para manter custo bounded por frame;
  assistant sem label `Slim` repetida; tools concluídas com cópia muted;
  Markdown com gap entre blocos raiz e tabelas GFM alinhadas na largura útil.
  Chrome compacto (2026-08-27, G328–G332): `FoldState::Auto` em thinking
  equivale a colapsado (corpo só expandido); bloco `Thought` omitido se vazio;
  `Enter details` só no grupo selecionado ou no último colapsado do run ativo;
  tool colapsada = nome + duração (sem `command=`/preview); shell humaniza
  `exit N` no wire; tools ativas e falhas permanecem em uma row bounded,
  priorizando nome/limite/progresso e razão curta redigida; footer `ctx` mostra
  ≥1% quando tokens > 0.
  Tools adjacentes (2026-08-27, G333–G334): calls concluídas consecutivas
  agregam visualmente mesmo com `ToolBatchId` distinto (`✓ 4 tools · shell ×4`);
  code inline Markdown usa `tool_accent` (`#7DCFFF`), não `code_rail`.
  Observabilidade de espera (2026-08-29, G344–G345): stream HTTP aberto sem
  conteúdo semântico usa label literal e deadline próprio; itens de reasoning do
  Responses acionam Thinking; Diagnostics preserva headers/primeiro byte/primeiro
  conteúdo. Shell ativo mantém comando bounded, limite e snapshot de saída 1 Hz
  visíveis, enquanto tools concluídas continuam compactas por padrão.
  Hardening de latência (2026-08-29, G346–G354): compaction background lenta
  deixa de ser aguardada obrigatoriamente pelo turno principal (removido em
  2026-10: compaction é única, Pi, sem background); batches formados
  apenas por `read`/`list`/`search`/`code_intel` executam com concorrência bounded
  4 e materializam resultados na ordem do provider, enquanto tools mutantes ou
  mistas permanecem seriais. O default operacional de output volta a 4.096 e o
  catálogo atua como teto; reasoning effort só entra no wire quando explícito.
  Append durável agrupa eventos com um `sync_data`; deltas adjacentes coalescem
  antes da saturação com telemetria de waits/high-watermark. A janela TUI de
  16 ms persiste entre batches, mas o primeiro conteúdo visível é imediato e
  uma barreira causal impede eventos migrados de ultrapassarem dados anteriores.
  OAuth mostra `Checking authentication`; gravação global de modelo é atômica.
  Latência Slim→provider (2026-08-27, G319): o client HTTP partilhado usa
  HTTP/2 (TLS) ou HTTP/1.1 keep-alive, `connect_timeout` 15s por endereço
  (failover IPv6→IPv4), ping HTTP/2 em idle, e o `send()` deixa de contar o
  upload do body nesse teto de connect — headers/upload seguem idle/wall.
  OAuth devolve a credencial em memória se restam mais de 30s e refresca em
  background abaixo de 10min; só espera o HTTP de refresh se o token já
  expirou ou resta ≤30s. Path ao vivo não anexa `ProviderCache` (sem hash
  canónico no POST). (O hard threshold com extract local, sem POST de
  summary, foi removido em 2026-10.) Tool results no wire do próximo turno
  capam em 16 KiB (artifact handle acima disso). Projector em lane cheia
  espera `lane_space` (teto 50ms) em vez de `sleep(1ms)`. Gzip não entra no
  SSE. Gateways OpenCode Go/ClinePass/Command Code permanecem hops extras.
  Login (2026-08-26): toast `No provider connected` é descartado em
  `AuthStateChanged`/Connected; `SLIM_PROVIDER_CACHE` só vai ao stderr headless,
  nunca à superfície TUI (cursor do composer).
  Tool calls OpenAI-compatible (2026-08-27, G312–G313): `arguments: null` em
  fragmento inicial equivale a argumentos ainda vazios e pode ser completado
  pelos deltas seguintes; diagnósticos de payload malformado nunca escrevem
  diretamente em stderr enquanto a TUI fullscreen possui o terminal.
  Persistência de login (2026-08-26, G295–G297): startup sem `--provider`
  restaura o provider API-key marcado como ativo; Anthropic/Codex OAuth mantêm
  `oauth_session` e refresh; erro de leitura/schema do auth file é Auth visível.
  Precedência permanece env/API-key antes do store persistido.
  Contexto Codex (2026-08-26): o footer `ctx Nk/32k` lia o default genérico do
  agent loop (`AgentLoopConfig::context_window_tokens = 32_000`), não o modelo.
  GPT-5.6 Sol/Terra/Luna passam a usar o catálogo Codex
  (`GET /backend-api/codex/models?client_version=…`) no host ChatGPT, com
  fallback bundled de 272_000 tokens (janela de input do cliente de código;
  ~256k efetivos no fator 95% da CLI). A API pública documenta 1,05M; o backend
  Codex é autoritativo por conta e `originator`. Override:
  `SLIM_CONTEXT_WINDOW_TOKENS` ou `ProviderRunOptions`.
  Poluição visual (2026-08-26, G257): `ArtifactStored` deixa de virar toast;
  `CompactionCompleted` vira bloco `system` colapsado na data lane; argumentos
  de tool são resumidos (`path=…`, todo in_progress) em vez de JSON cru; toasts
  ocupam uma row cada, truncados pela largura, e info expira aos 5_000 ms no
  `FrameClock`.
  Uso geral (2026-08-26, G258–G261): default Codex headless e TUI compartilham
  `gpt-5.6-sol`; skills `run.ps1` lançam path DOS (jail canônico intacto);
  `--headless` sem provider exige `--fake` ou Auth; cada turno TUI Success
  anexa user+assistant em `ProviderRunOptions.history` para o POST seguinte
  (resume durável continua caminho separado).
  Esc/Ctrl+C (2026-08-26, G262): Esc no estágio API key do login volta à lista
  de providers; Ctrl+C é global (cancela run, sai se o composer está vazio,
  limpa o rascunho na primeira vez) e não é engolido por overlay de modelo,
  effort ou palette; ETX (`\u{3}`) conta como Ctrl+C. Login em progresso
  anuncia `Esc cancel · Ctrl+C cancel`.
  Command Code / ClinePass (2026-08-26, G263): quinto item do `/login`,
  quarto grupo no overlay `/model`, catálogo ao vivo em
  `https://api.commandcode.ai/provider/v1/models` (público) e
  `https://api.cline.bot/api/v1/models` (Bearer); slugs `cline-pass/*` e IDs
  Command Code válidos são aceitos mesmo ausentes do bundle.
  Latência de provider (2026-08-26, G265–G272): a conversa canônica
  pós-compaction volta para a TUI e evita summary repetida; modelos conhecidos
  de ClinePass/Command Code/Anthropic usam suas janelas catalogadas antes do
  fallback de 32k; o catálogo Codex é lido cache-first e só atualiza em
  background. Os seis providers compartilham o pool HTTP do processo, com
  timeout separado de connect/idle/wall. A ActivityRail distingue compaction,
  conexão, headers, primeiro byte, primeiro evento semântico e preparação de
  tool sem argumentos. (O summary com reasoning low e teto de 2.048 tokens foi
  removido em 2026-10: o summary preserva o esforço de reasoning da sessão e o
  teto de saída é min(0,8 × reserve_tokens, limite de saída da request); ver
  docs/reference/CLI-AND-RUNTIME.md.)
  Usage OpenCode Go (2026-08-26, G298): o wire Chat Completions pode publicar
  snapshots cumulativos terminais; o transporte mantém o máximo observado por
  componente e entrega um único total após o stream. Outros providers seguem
  fail-closed para terminais conflitantes.
  Troca simétrica de provider (2026-08-27, G314–G315): selecionar um modelo no
  overlay unificado reutiliza a credencial salva do grupo de destino entre
  Codex, OpenCode Go, ClinePass e Command Code, reconstrói a request e persiste
  o provider ativo. Codex conserva a sessão OAuth para refresh; os outros três
  usam suas API keys irmãs. `/login` só é exigido quando a credencial do
  destino não está salva.
  Tool calls em Chat Completions (2026-08-27, G316): somente um terminal
  `tool_calls`/`function_call` autoriza publicar e executar os deltas acumulados.
  Um `stop` normal descarta placeholders pendentes, inclusive `arguments:null`,
  sem invalidar o texto já concluído. Terminais de ferramenta continuam exigindo
  identidade, nome e argumentos JSON válidos; Codex/Responses preserva o terminal
  `completed` e Anthropic Messages preserva seu lifecycle de content blocks.
  Hardening terminal-authoritative (2026-08-27, G317): todos os formatos de
  placeholder/malformação Chat Completions (`null`, `{}`, `function:null`,
  container/tipo/índice/nome/argumentos inválidos e fragmentos conflitantes)
  ficam provisórios até `finish_reason`. Em `stop`, são inertes e nunca executam;
  em terminal de ferramenta, qualquer membro inválido contamina o lote inteiro.
  Placeholder anterior pode ser substituído por call válida posterior. As
  fronteiras estritas de Codex/Responses e Anthropic não mudam.
  O gate ConPTY resolve binário por caminho/hash, usa provider
  loopback e matriz 120/80/60/40/32; neste host conhost emitiu apenas o probe,
  portanto o teste físico permanece `#[ignore]`;
  Organização TUI/headless (2026-08-26, G273–G278): novos turnos têm uma row de
  respiro sem separar blocos internos; page-fill usa a métrica canônica do
  `prompt_id`; cwd trivial não ocupa SessionRail; `border_focus` volta ao token
  `#4F7D5E`; grupos mostram nomes/contagens e aceitam Enter direto no live edge;
  headless text oferece timeline opt-in por `--verbose`, genérica para todos os
  providers e sem argumentos/output;
  Hardening global pós-auditoria (2026-08-26, G279–G292): tools e entradas locais
  têm limites explícitos com drenagem/paginação; busca `rg` usa framing NUL
  compatível com caminhos Windows; restauração do console preserva code pages de
  entrada e saída separadamente; fila de prompts tem teto 8; composer mantém
  contagem incremental e coalesce de texto para latência constante em drafts
  longos. Esses contratos são provider-agnostic e não alteram protocolo de rede;
  Compactação (2026-10, substitui a Parity+ de 2026-08): há um único método, o
  padrão do Pi portado em Rust. Dispara quando o contexto passa
  `janela - reserve_tokens` (default 16384), mantém 20k tokens recentes
  (`keep_recent_tokens`) e produz um único summary pelo modelo mais as listas
  de arquivos lidos/modificados. Não há compactação em background, estados
  `preparing`/`ready` nem extract local; `/compact [instruções]` compacta na
  hora quando a sessão está ociosa e overflow compacta e repete uma única vez
  (detalhes em `docs/reference/CLI-AND-RUNTIME.md`, "Compactação de contexto").
  Checkpoints schema v2 encadeiam resumo, anchor, fingerprint, usage, duração e
  inventários bounded; recovery inválido recua para o histórico integral. A
  configuração `[compaction]` é mesclada campo a campo. O mecanismo usa o mesmo
  adapter/modelo selecionado e vale para os seis providers. Accounting terminal
  repetido com valores idênticos é idempotente no runtime, cache e summary; uma
  repetição conflitante continua falhando de forma fechada;
- Usage Ledger v2 mantém input novo, cache write/read, output e reasoning
  separados por request; registra payload, latência, retry/cancelamento e
  compactação, marca economia de compactação como estimada e calibra requests de
  texto por provider/modelo via EWMA sem tokenizer; conclusão validada exige
  `ValidationGreen` posterior à última mutação e ausência de erro terminal;
- Causal Governor receipt-driven (2026-08-31): cada chamada produz um único
  `PreparedToolInvocation` tipado antes do governor e um `ToolExecutionReceipt`
  com dependências, stamps, mutações, revisões, bytes e tempos observados pela
  própria ferramenta. `read`, `list`, `search`, `write` e `patch` não sofrem
  segunda varredura causal; o caminho comum usa fast stamps e não hash integral.
  Validações são voláteis, não reutilizáveis e vinculadas à revisão causal em que
  começaram; lotes mutantes preparam cada chamada JIT e lotes read-only preparam
  uma vez antes da execução concorrente;
- snapshot imutável de `list` (2026-08-31): a primeira página enumera e ordena o
  diretório uma vez; continuações validam cursor, TTL e path, clonam somente o
  `Arc<Vec<PathBuf>>` sob o mutex e montam a fatia após liberar o lock, sem novo
  `read_dir`. Mudanças aparecem apenas em nova listagem sem cursor; snapshot
  ausente, expirado ou evicto pede nova consulta em vez de reconstrução silenciosa;
- code intelligence LSP sem releituras (2026-08-31): `DocumentStore` e o cache
  local de cada operação compartilham `Arc<str>`, índice de linhas e fast stamp;
  conversão de posições e contexto não acessam o filesystem, e staleness usa
  versão LSP, revisão do workspace, stamp e versão publicada dos diagnósticos.
  Discovery é bounded por workspace/configuração/PATH, com validação barata das
  entradas positivas fora do mutex;
- prompt cache nativo por capability (2026-09-01): adapters declaram suporte a
  chave, opções, breakpoints, TTL e métricas read/write. OpenAI oficial e os
  protocolos Responses emitem uma chave limitada à classe estável
  wire/model/system/tools/política, sem sessão, credencial ou histórico;
  Anthropic usa cache automático top-level e breakpoints explícitos após tools
  e system, inclusive após compaction. TTL estendido e replay local de respostas
  permanecem desligados;
- layout do transcript (2026-08-31): sem inspector docked, a conversa usa toda a
  largura disponível do scrollback; o cap de 144 células permanece somente no
  workspace compartilhado com inspector docked;
- anti-loop nativo (2026-09-04): a primeira releitura após compactação entrega
  novamente o conteúdo; limites numéricos respeitam env > TOML na CLI/TUI;
  falhas reutilizam a identidade causal e avisos orientam o próximo turno,
  dentro do limite existente de duas mensagens. Finalização distingue ausência
  de progresso de orçamento esgotado, reduz campos de saída existentes a até
  2048 tokens e usa `low` somente quando o catálogo local confirma suporte;
  modelos high-only mantêm o esforço configurado;
- verificação integral mais recente: workspace verde (74 suítes / 1211 passed /
  0 failed / 3 ignored — ConPTY físico / 0 compiler warnings; 2026-09-06,
  `cargo test --workspace` sem `--skip`), incluindo
  proptest, fault injection, golden matrix e E2E offline do bridge; Grok Slice 2
  fechado após 16 passes Fusion sem achados finais. Grok Slice 3 recebeu um
  único revisor independente final após G85–G179; seus achados G180–G183 foram
  corrigidos com gate integral verde: snapshots/usage u64 por request
  incluem summary e overhead system/tools; accounting normal permanece em uma
  ordem única e cancel aguarda identidade terminal antes da próxima run; cache
  bounded por entrada/bytes/total e cancelável particiona configuração/query/
  header/credential scope sem expor segredo; redaction cross-delta ordena
  secrets sobrepostos do mais longo ao mais curto; Codex preserva query,
  mantém output cap somente como reserva local e não serializa
  `max_output_tokens` no contrato subscription de `backend-api/codex/responses`;
  truncation recebida continua classificada; outcome não bem-sucedido e overflow nunca
  viram exato nem faturável; parsing tool/index/type/remote-error é fail-closed
  e bounded; summary/sequence/artifact preservam causalidade; footer 40×8
  preserva contexto+totais. No último gate integral, Clippy TUI ficou sem
  warnings e o corpus de 4.968.694 bytes mediu p95 warm input→frame 0,757 ms
  ≤16 ms e scroll 0,533 ms. Grok Slice 4 foi fechado após um revisor único:
  prompt page-fill até overflow, anchor `(BlockId,row_offset)`, Home/End
  distintos, prioridade de setas para overlays, lookup BlockId O(1), medida
  pré-reducer e scrollbar width-aware. Gate final: 63 suítes / 559 testes,
  0 falhas / 0 warnings / 1 ConPTY ignorado; p95 input→frame 1,148 ms e scroll
  1,202 ms. Grok Slice 5 foi fechado após um revisor único sem bloqueadores:
  SessionRail conversacional em transcript `≥80×12`, cwd one-row display-safe,
  projeção compartilhada fullscreen/ViewModel e contexto único rail/footer.
  Gate final: 63 suítes / 566 testes, 0 falhas / 0 warnings / 1 ConPTY ignorado;
  p95 input→frame 1,024 ms e scroll 0,773 ms. `refresh-slim.ps1 -Test`
  recompilou e implantou os Slices 1–5 com `OK:` em 2026-08-23 21:08:21.
  Limpeza pós-deploy removeu 22.515 artefatos / 12,4 GiB naquele checkpoint.
  G191 corrigiu o contrato Codex subscription: `max_output_tokens` permanece
  reserva local e não entra no wire; OpenAI-compatible/Anthropic preservam seus
  campos suportados. Gate fresco: 63 suítes / 566 testes, 0 falhas / 0 compiler
  warnings / 1 ConPTY ignorado; `refresh-slim.ps1 -Test` imprimiu `OK:` e
  implantou SHA-256 `DACD9EF9F4669518B8443A65C2E95FB7DD4EF442022A308C8D6A71DD82733BA8`.
  `CURRENT_SCHEMA_VERSION=1` e writer v1 default preservados. G320 (2026-08-27)
  alinha Skills ao shell: cancelamento e timeout encerram a árvore de processos
  antes do `wait` e da drenagem dos pipes, impedindo efeitos descendentes tardios;

#### O que precisa ser corrigido antes de continuar M3

A fila **atual** de wiring do agente (sem inspectors/caches/M0) está em
[PROXIMAS-ETAPAS-AGENTE.md](PROXIMAS-ETAPAS-AGENTE.md). Os itens 1–2 e 4–7
abaixo permanecem no contrato TUI e estão **WONTFIX** nesse ciclo de harness
leve, salvo prova de que são o menor caminho para o loop pedir input.

1. **P0 — provar o ciclo físico Windows.** PTY/ConPTY E2E está implementado
   (`crates/slim-cli/tests/tui_pty.rs`) mas ignorado neste ambiente sem console;
   rodar em console físico e validar restore/IME/mouse na matriz §25.
2. **P1 — completar contratos M0.** Sequences monotônicas por stream,
   `SurfaceBackend` trait compartilhada entre MemorySurface e Fullscreen,
   variantes Plan/Compaction/Custom do block model.
3. **P1 — Todo/Plan/Goal na superfície TUI.** O harness durável e o
   `RuntimeCapabilityBridge` persistem operações tipadas; falta projetar
   `TodoChanged`/`PlanChanged`/`GoalChanged` no runtime/TUI e fechar os fluxos
   visuais de aprovação/input de Plan/Goal/Input.
4. **P1 — ParseCache e LayoutCache dedicados.** O WrapCache cobre alturas e,
   para o corpo em streaming, guarda o prefixo estável já projetado (termina em
   linha em branco fora de fence, seguida de um bloco que se parseia igual
   sozinho), de modo que cada flush reparseia só a cauda; o corpo completo é
   projetado inteiro ao mudar de lifecycle. Faltam o cache geral de Markdown
   parse e o LayoutPlan das chaves §12.3.
5. **P2 — métricas §26.** Contadores de latência/cache/lane existem nos testes
   e no bench, mas não são exportados como telemetry de runtime.

Fechado em 2026-08-29: inspectors Changes/Activity/Session/Diagnostics,
busca no transcript, clipboard Unicode e anexos locais estão ligados ao fluxo
real, com degradação explícita e testes golden (G340–G341).

#### Regra de atualização deste checkpoint

- **Implementado:** usado pelo binário normal e coberto por teste observável.
- **Parcial:** existe uma fatia real, mas faltam entregas ou gate do milestone.
- **Scaffold:** tipos/helpers existem sem wiring completo no produto.
- **Concluído:** somente após executar o gate normativo inteiro; presença de
  arquivos ou testes unitários isolados não basta.

### 1.2 Direção visual revisada

**Revisão de 13/11/2026 (leveza, hierarquia e chamadas):** nenhum token de cor
novo e nenhum timer novo; saem um token (`thinking_accent`), um timer (a
retenção de 1,5 s dos grupos) e três movimentos. O que continua valendo das
revisões abaixo é o que esta não substitui.

- **Chamada em execução.** A row recolhida de um comando em execução é o
  comando, o relógio e a última linha de saída: `⠋ $ cargo clippy · 5s ·
  Checking slim-tui…`. Os contadores `out N B · err N B` ficam só nos detalhes
  (Enter), e `limit Ns` aparece na row apenas quando o comando já gastou 80% do
  limite. Substitui, em §15.2.1, "tools ativas mantêm nome, limite e progresso".
- **`✓` só para o que passou.** O cabeçalho de um grupo que nomeia as chamadas
  (`✓ Editou src/lib.rs · $ cargo test`) lista apenas as concluídas com sucesso;
  a falha continua na row `✕` própria logo abaixo, e a contagem (`1 edição, 4
  comandos`) continua contando todas.
- **Recibo é o resultado; a row `Trabalhou` é o processo.** O recibo só existe
  quando o turno alterou arquivos (ou foi interrompido tendo rodado comandos) e
  diz arquivos, linhas e, se for o caso, `último comando falhou`:
  `✓ 2 arquivos · +2 -4   Ctrl+D diff`. Duração e número de comandos deixam o
  recibo: a duração fica sempre na row `▸ Trabalhou 12s · …`, inclusive quando há
  recibo. O marcador é `✓` verde, `✕` vermelho se o último comando falhou e `■`
  âmbar com `interrompido`; o `✓` muted de turno sem arquivo deixa de existir
  porque esse recibo não é mais emitido. Substitui o recibo de 28/09/2026 e a
  regra de 05/10/2026 que tirava a duração da row quando havia recibo.
- **Contagem parcial legível.** O limite inferior das linhas (um `write` não
  carrega diff) é dito depois do número, `+2 -2 ou mais`, no lugar do prefixo
  `~`. A dica à direita diz o que a tecla abre: `Ctrl+D diff`.
- **Um tempo só para a ferramenta concluída.** A chamada concluída entra no
  grupo no quadro em que termina e assenta em 249 ms (`TOOL_SETTLE_MS`), o mesmo
  tempo do toast e dos demais blocos. Sai a retenção de 1,5 s
  (`TOOL_GROUP_HOLD_MS`, `tool_hold_epoch`) e o memo que a acompanhava.
- **Headings.** H2, H3 e níveis abaixo são marfim em negrito; só o H1 leva o
  sublinhado. Nenhum nível fica mais fraco que o corpo que ele titula. O token
  `thinking_accent`, que só servia ao H3, sai do tema. Substitui o H3 de
  20/10/2026 e de §19.5.
- **Narração entre chamadas.** A prosa que o agente escreve antes de continuar
  trabalhando no mesmo turno (seguida de pensamento, outra prosa ou chamada)
  rende em `secondary_text`; a resposta, o último trecho de prosa do turno, fica
  em `text`. É só tom: mesma row, mesma medição.
- **Prompt sem rótulo.** O prompt começa ao lado do marcador, `● texto`, sobre a
  banda; a row `● Você` deixa de existir e as continuações alinham na coluna 4.
  Sem cor, e em 16 cores, o marcador é `>`. Economiza uma row por turno.
- **Cabeçalho do agente em uma row.** `● Slim ─────` leva o rótulo e a régua na
  mesma row, com a régua em `border` do fim do rótulo até a borda.
  `ResponseHeader::rows()` volta a 1 (2 com `lead_blank`). Substitui a régua em
  row própria de 18/10/2026.
- **Rail quieto.** O rail do turno só leva cor no que está vivo: verde na prosa
  em streaming, violeta no pensamento em curso, azul na chamada em execução. O
  que assentou (resposta, pensamento, chamadas, `Trabalhou`, recibo) e o bloco
  de erro usam `border`; o prompt mantém o marfim e a row do rótulo `● Slim`
  mantém o verde de identidade. O bloco de erro passa a ter rail, então a falha
  lê dentro do turno. Substitui os tons por dono de 18/10/2026.
- **Borda do composer.** Sempre `border`; o foco é dito pelo `>` em `accent`. A
  borda não alterna para `border_focus` nem pisca ao voltar o foco.
- **Código inline.** Em truecolor e 256 cores, texto em `text` sobre um chip um
  degrau acima de `code_bg` (`code_bg` misturado 10% com `text`), que é o que o
  separa da prosa sem trazer um segundo tom para a frase. ANSI16 e no-color
  mantêm `tool_accent`. Substitui o `tool_accent` sobre `code_bg` de 24/10/2026.
- **Um indicador vivo por vez.** Quando o transcript já mostra a fase (um
  pensamento ou uma única chamada em execução visível), o spinner fica nessa
  row e o rodapé mostra o total parado: `○ Trabalhando · 8s · Esc parar`. Com
  várias chamadas vivas, ou a row fora da viewport, o spinner volta ao rodapé.
  Execução parada há 12 s troca o spinner da row pelo quadro lento de 1 Hz;
  reduced motion mantém `○`.
- **Movimento contido.** Saem a varredura do rótulo `Pensando`, a varredura do
  nome `Slim` no cabeçalho pendente e o brilho de chegada (na resposta e na
  cauda do pensamento). Ficam o spinner, o caret, o assentamento de 249 ms e a
  luz única do `SLIM` na welcome. O spinner avança a cada tick (cerca de
  12 passos por segundo, uma volta em 0,83 s), como §15.4 já prescrevia: um
  passo a cada 166 ms lia como spinner travado. Substitui a varredura de 28/09 e 20/10 e
  o brilho de 05/10/2026.
- **Vocabulário do rodapé.** `Trabalhando` é o nome único da execução sem fase
  própria: substitui `Em atividade` e o rótulo `execução Ns`.
- **Quem e o quê, juntos.** O provedor sai da direita da SessionRail e passa a
  abrir a linha do modelo no rodapé: `Auto · Anthropic · GPT-5.6 Sol (high)`.
  Quando a linha não cabe, o provedor é o primeiro a sair; modelo e esforço
  ficam.
- **TODO compacto.** `TODO {tarefa ativa} · 1/3 · 1 bloqueada · parada`: a
  tarefa ativa lidera e é a única parte que trunca; contagem, bloqueio e parada
  nunca são cortados.
- **Paleta de comandos.** Uma row por comando, com a descrição sempre na
  coluna à direita do nome; sai a row de descrição sob o item selecionado.
- **Popups limpos.** O dropdown de `/` e `@` e o overlay de jobs limpam a área
  inteira, e até duas células de sobra até a borda da tela, antes de pintar, para
  o transcript não aparecer por trás das bordas.

**Revisão de 24/10/2026 (tons da resposta e do turno):** nenhuma cor, row ou
timer novo; três tons voltam ao que os tokens prometem e o contrato passa a
descrever o que a row de ferramenta já mostrava.

- **Régua do código.** A régua `│` de um bloco de código, de um diff e dos
  detalhes de uma ferramenta aberta usa `code_rail` sobre o fundo do bloco. Antes
  o estilo do bloco sobrepunha a cor do texto e a régua saía em marfim, tão forte
  quanto o código (14,6:1 contra 3,2:1 sobre `code_bg`).
- **Código inline.** Passa a `tool_accent` sobre `code_bg` também em truecolor e
  256 cores, o tom que ANSI16 e no-color já usavam. Só a superfície (1,14:1 contra
  o transcript) não o separava da prosa, que tem o mesmo marfim. Substitui, para
  code inline, o texto marfim da revisão de 26/09/2026 (fase 1).
- **Rail do rótulo do agente.** A row `● Slim` leva o verde de identidade no rail
  qualquer que seja o primeiro bloco do turno (pensamento, chamada ou prosa);
  antes herdava o tom desse bloco (violeta, cinza ou verde). No cabeçalho
  pendente sob o prompt, a row do rótulo também é verde e a régua abaixo dele fica
  sem rail, como a do cabeçalho de um turno.
- **Row de ferramenta concluída.** §15.2 passa a descrever o que o código já
  fazia: alvo, tamanho da edição e o primeiro segmento do resultado.

**Revisão de 22/10/2026 (espaçamento da resposta):** nenhuma cor, row de
chrome ou timer novo; muda só a projeção do Markdown.

- **Lista sob o rótulo.** Uma lista na raiz que segue um parágrafo sem linha em
  branco na fonte (`**O que mudou**` e logo abaixo `- item`) fica colada a ele,
  em vez de a uma row vazia de distância: o rótulo agrupa com a sua lista, não
  com a seção anterior. Com linha em branco na fonte, ou depois de um heading,
  o gap continua. Substitui, para esse caso, a row vazia entre blocos raiz de
  §15.2.
- **Código dentro de item de lista.** O bloco cercado começa em row própria (antes
  o texto do item e a primeira linha de código saíam emendados na mesma row,
  com a régua antes do marcador) e recua sob o texto do item, inclusive o de um
  item externo depois de uma lista aninhada; o recuo fica fora da superfície do
  código, antes da régua `│`.
- **Respiro depois da régua.** A régua `┄` e uma row vazia no fim de um bloco de
  código contam como conteúdo, então o bloco seguinte mantém a row vazia de
  §15.2 também depois delas.

**Revisão de 20/10/2026 (recálculo, movimento e estrutura da resposta):** três
frentes, nenhuma cor nova e nenhum timer novo. O que o olho vê muda pouco; o que
a TUI deixa de refazer a cada quadro muda muito.

- **Menos recálculo.** Editar o rascunho avança `revisions.composer`, não
  `content`: o transcript não é remedido por tecla. Um pedido de interação
  pendente é procurado uma vez por revisão de conteúdo. A janela de retenção
  das ferramentas (`tool_hold_epoch`) é memorizada por revisão e relógio, e
  `height_index` e o líder do grupo a consultam em vez de varrer os blocos. Na
  resposta em streaming só a cauda (o último bloco lógico) é reembrulhada a
  cada geração; o prefixo já estável é embrulhado uma vez por largura. O caret
  é pintado como remendo de uma célula depois do cache, então piscar não
  invalida linha alguma. Um redimensionamento espera 50 ms de calma antes de
  redesenhar. A fila persistente de prompts não copia o composer em
  `SyncClock`, `Tick` e `StatusTick`. Um bloco estável grande demais para o
  LRU (linhas acima de 256 KiB, corpo acima de 128 KiB) fica num dos slots dos
  blocos em escrita em vez de ser reembrulhado a cada quadro.
- **Entrada fora da thread da UI (Unix).** `crossterm::event::read` bloqueia
  até existir um evento público; bytes que não viram evento (resposta do
  terminal, escape parcial como Alt+[, um resize que consumiu a borda de
  prontidão do teclado) prendiam o loop até a próxima tecla. A thread
  `slim-tui-input` é a única que lê o crossterm e entrega lotes pelo sinal de
  wake; o loop espera só nesse sinal. Como ela fica na espera do próprio
  crossterm, o `SIGWINCH` chega a uma UI ociosa na hora. No Windows o loop
  continua lendo o console diretamente.
- **Movimento que para quando não há o que mostrar.** O clock de 83 ms não
  roda depois de 12 s sem conteúdo útil do provider: o spinner do rodapé e do
  cabeçalho `Pensando` passam ao quadro lento de 1 Hz até o conteúdo voltar.
  O progresso de uma chamada de ferramenta sendo escrita pelo modelo
  (`Preparing tool · … KB`) conta como conteúdo, e uma ferramenta em execução
  não é estagnação: o clock segue e o rodapé diz há quanto tempo ela está sem
  progresso. O terminal sem foco continua animando o run (é comum acompanhá-lo
  de outra janela); só a luz da welcome exige foco, e uma tecla ou colagem
  vale como foco quando o `FocusGained` não chega. O brilho de chegada
  dura seis ticks (498 ms), o mesmo período do caret. A varredura tem uma
  velocidade só, uma célula a cada dois ticks, para qualquer rótulo, em vez de
  um período fixo que corria mais depressa nos rótulos longos. A luz
  do `SLIM` da welcome passa uma vez depois do lançamento e a tela fica parada;
  a welcome continua sem redraw periódico. No macOS, "Reduzir movimento"
  (`com.apple.universalaccess reduceMotion`) vale como a opção do Windows.
- **Resposta mais estruturada.** A régua `---` do Markdown é uma linha `┄` de
  largura total no tom da citação. Itens de lista quebram com recuo pendurado:
  a continuação alinha ao texto do item, não ao marcador. `####` e abaixo
  rendem como H3; H3 é negrito no violeta do raciocínio. O cabeçalho de tabela
  é negrito no tom do texto. `~~tachado~~` risca, `- [x]` e `- [ ]` viram
  caixas e uma imagem vira `[imagem: alt]`. Os detalhes de uma ferramenta
  aberta ficam na mesma superfície de um bloco de código, com a régua `│` e o
  fundo `code_bg`; sob eles, `carregando…` enquanto uma página está a caminho e
  `⋯ Enter para mais` quando há outra página. A row de uma ferramenta
  selecionada diz à direita o que Enter faz nela (`Enter detalhes`,
  `Enter recolher`, `Enter mais`), como o cabeçalho de um grupo. Notas de
  sistema e de atividade quebram sob o próprio prefixo em vez de serem
  cortadas.

Fica como está, por contrato já testado: a URL de um link não aparece (só o
texto), a manchete da prosa intermediária não entra na row `Trabalhou`, a
linha de ferramenta ao entrar num grupo chega já no tom de repouso, e a
ferramenta recém-concluída segue com os oito degraus de assentamento.

**Revisão de 18/10/2026 (estrutura do transcript e painéis de largura total):** a
paleta não muda — nenhum token de cor entra ou sai. O que muda é onde cada tom
trabalha: o turno ganha um rail contínuo, o cabeçalho do agente ganha uma régua,
e os seletores deixam de ser caixas centradas para virar painéis que ocupam o
terminal, no idioma do seletor do Devin CLI. Nenhum timer novo: o movimento
continua sendo o que já existia (spinner, sweep, brilho de chegada, settle).

- **Rail do turno.** A primeira célula de cada row de um turno carrega `▌` no tom
  do dono: marfim no lado do usuário, verde de identidade no do agente, violeta
  no pensamento, o azul de indicador vivo numa chamada em execução e o cinza
  quieto no trabalho assentado e no recibo. O rail é pintado depois das rows do
  bloco, sobre as superfícies que já estão lá (a banda do prompt, um diff, um
  bloco de código), e começa no rótulo que abre o turno: a row em branco acima
  dele, a régua abaixo, as rows de respiro entre blocos e a row em branco que
  separa dois turnos ficam sem rail. Uma row sob o cursor do teclado mantém o
  `>` no lugar do rail. Sem cor o rail é `|`. A área de cópia da seleção começa
  na coluna 2, então o rail nunca entra no texto copiado. Substitui, em §15.2, o
  gutter vazio de duas células em todas as rows.
- **Régua de abertura do turno.** O cabeçalho `● Slim` passa a fechar com uma
  régua de largura total, então cada turno abre como uma seção e o trabalho do
  agente lê sob a própria borda. `ResponseHeader::rows()` sobe de 1 para 2 (e de
  2 para 3 com `lead_blank`); a altura medida e a pintura continuam vindo da
  mesma derivação, e o cabeçalho pendente do prompt espera com as mesmas rows.
  Substitui, em §15.2.1 e §21.4, o cabeçalho de uma row só.
- **Ar na banda do prompt.** A banda do prompt fecha com uma row de ar própria,
  em vez de uma row em branco fora dela, para o turno seguinte nunca encostar no
  texto. Nenhuma row nova: a que existia mudou de fundo. (Substituído em
  15/11/2026: o ar volta a ficar fora da banda — ver §15.2.1.)
- **Seletores de largura total.** `/model`, `/effort`, `/resume`, `/rewind` e a
  paleta de comandos (`/` ou Ctrl+P) deixam de ser caixas arredondadas centradas
  e passam a ser um painel que ocupa o terminal, com réguas em vez de borda:
  cabeçalho `› /model` com o contador à direita, linha de filtro `/ ▏…` com o
  caret, a lista, o bloco de detalhe do item focado sob uma régua e a barra de
  dicas fechando o painel. A linha de filtro cede antes da lista e o bloco de
  detalhe cede primeiro, então um terminal curto continua mostrando o que
  importa. Substitui, em §15.7 e §15.8, a caixa central com título, o filtro no
  título e o rodapé `n/total · dicas`.
- **Foco e colunas do seletor.** A row focada é uma barra de largura total com
  `›` no azul de navegação, o rótulo no mesmo azul em negrito e a linha em
  `MENU_SELECTION_BG`; as demais rows usam `·` mudo e o tom de texto. No
  `/model`, o esforço vira um campo de coluna fixa (`← ▰▰▰▱ →` onde o cursor
  está, o medidor em repouso nas outras rows) seguido do nível, com a coluna do
  nome limitada a 32 células e o restante no espaço antes da coluna da direita,
  que diz o que muda por row (`● em uso`, `⇥ velocidade Normal`). O cabeçalho de
  grupo põe o caret de dobra no gutter e o título um passo fora dos modelos, que
  seguem indentados sob ele. No `/effort`, cada nível mostra sua posição na
  escada, a descrição na mesma row e o `● em uso` na row do nível ativo; a
  descrição de cada nível passa a ser em pt-BR, como o resto do chrome.
  Substitui, em §21.4, o foco em tom de texto e o medidor na coluna da direita.
- **Dicas com glifos.** As barras de dica dos seletores usam `↵`, `⇥`, `↑↓` e
  `←→` no lugar das palavras (`Enter`, `Tab`), com `Enter`/`Tab`/`Esc` por
  extenso quando não há cor. A paleta descreve o comando focado em uma row
  própria, indentada sob o rótulo, como o seletor do Devin CLI; a lista do
  composer (uma row por sugestão) mantém a descrição ao lado.
- **Diálogos continuam caixas.** Login, jobs, MCP, inspetor e o cartão de
  aprovação seguem centrados com borda e fundo rebaixado; só eles recedem o
  transcript atrás (`dimmed_modal_open`). Um seletor de largura total não tem o
  que receder: ele pinta por cima.
- **Chip do provedor no rail.** A ponta direita do rail de sessão passa a dizer
  com quem a sessão está falando (`● Anthropic`), quando há largura para isso e
  uma sessão autenticada. O modelo, o esforço e o contexto continuam só no
  rodapé, que é quem os possui (§14.1).

Esta revisão substitui as prescrições conflitantes de §15.2, §15.2.1, §15.7,
§15.8 e §21.4, citadas em cada item; os registros históricos de §1.1 e §30
continuam descrevendo o passado.

**Revisão de 05/10/2026 (roda do mouse e identidade do workspace):** a roda do
mouse deixa de se comportar como seta, e a rail do topo passa a dizer onde o
Slim roda sem exigir leitura. Nenhuma row, timer, token de paleta ou fonte de
dados nova.

- **A roda só rola.** Antes, a roda emitia o mesmo `ScrollIntent::Up/Down` das
  setas e o reducer o tratava como navegação por dobras: do live edge, `Up`
  prendia a vista no último bloco dobrável visível; com o transcript cabendo na
  viewport, `Up/Down` saltavam entre âncoras dobráveis; e a seleção era
  derivada do bloco em que a âncora fixada repousava. O resultado era o marcador
  `>` e a dica `Enter expandir` aparecendo, durante uma execução, em qualquer
  linha onde a roda parasse. Agora a roda (`Action::WheelScroll`) move a
  viewport e mais nada: nunca seleciona um bloco, nunca desenha o `>` nem a dica
  `Enter …`, nunca salta entre rows dobráveis. Se o transcript cabe, a roda não
  faz nada (sem fixar, sem contador de não vistos, sem `End recentes`), e do
  live edge uma roda para cima sobre conteúdo que cabe continua no live edge.
  Se há mais conteúdo que rows, o passo é o de antes e a roda para baixo no
  fundo volta ao live edge. O estado de rolagem registra de onde veio a fixação
  (`ScrollState.pointer`): a seleção só é derivada quando ela não veio da roda.
  Setas, PgUp/PgDn, Home/End e Enter na row selecionada mantêm o comportamento
  de antes, inclusive a seleção e a navegação por dobras; um movimento de
  teclado depois da roda seleciona de novo a partir de onde a vista está, e a
  roda depois de uma seleção por teclado a solta. Busca e clique que fixa a
  vista continuam selecionando como antes (um clique em row dobrável faz o que
  fazia). O cartão de aprovação e o painel do inspetor continuam donos da roda
  sobre eles. Substitui, em §15.2 (seleção de teclado como `BlockId` na
  `ScrollAnchor`), a leitura de que toda vista fixada seleciona o bloco sob a
  âncora, e a regra de §18 de que roda e setas compartilham o comportamento de
  navegação (compartilham só o `ScrollMetrics`).
- **Identidade do workspace.** O diretório home aparece como `~` (comparação
  sem distinção de maiúsculas e de separador, com a mesma detecção de home de
  `is_trivial_cwd`): `SLIM · ~\Projects\Slim`; um caminho fora do home não
  muda. A última componente, a pasta do projeto, fica no tom de texto, e o
  caminho pai e os separadores continuam quietos, como o título da sessão já
  tinha a sua faixa; com título, ele continua na frente
  (`SLIM · <título> · ~\Projects\Slim`). Com pouca largura o pai cai primeiro,
  por componentes inteiros, e a pasta é o último a ceder: `~\Projects\Slim`,
  `…\Projects\Slim`, `…\Slim`; só uma pasta mais larga que o espaço é cortada,
  pela esquerda. Sem cor a pasta se distingue só por peso (negrito, porque os
  tons colapsam); em ANSI16 os tons continuam distintos e não há negrito.
  Substitui, em §14.1, o `SLIM · cwd` em um tom só e o corte do meio de
  `truncate_middle` para o cwd da rail.

**Revisão de 05/10/2026 (organização do transcript e movimento de estado):** o
transcript de um turno concluído separa o trabalho da resposta, os grupos pequenos
dizem o que fizeram, e três sinais de estado ganham movimento. Nada anima
altura, layout ou posição de texto, não há timer novo (os quadros vêm do clock
de 83 ms que já roda durante execução ou streaming e dos limites de 83 ms já
agendados para a ênfase de 249 ms), e movimento reduzido mostra o estilo estável.

- **Trabalho e resposta.** Quando uma execução termina bem e seu último bloco é
  a resposta do agente, tudo o que fica entre o cabeçalho `● Slim` e essa
  resposta vira uma row recolhida: `▸ Trabalhou 12s · 4 leituras, 2 edições, 2
  comandos`. O trecho é inteiro, do primeiro bloco do agente à resposta, e
  inclui o que não é o agente trabalhando: perguntas e aprovações respondidas,
  avisos do sistema (uma compactação no meio da execução) e um prompt enfileirado
  enquanto ela rodava. A contagem usa os substantivos do grupo (leituras, buscas,
  edições, comandos, nessa ordem) e a duração, o formato do recibo (`12s`,
  `1m05s`), ambas sobre o turno todo; a duração vai do início do primeiro bloco
  ao fim do último, some quando os blocos não têm tempo (sessão restaurada) e
  também quando o turno tem recibo, que já a diz (`▸ Trabalhou · 4 leituras, 2
  edições, 2 comandos` sobre `✓ 2 arquivos · … · 12s`). Cada falha continua visível, uma row por falha um passo para dentro,
  como num grupo recolhido (`✕ $ cargo test · exit 101`, `×N`, `depois
  passou`). Enter na row a abre: ela vira `▾ Trabalhou …` e, abaixo dela, o
  transcript é exatamente o de antes (os mesmos grupos, na mesma ordem); Enter
  de novo a recolhe. Só dobra um turno concluído: nunca com a execução ativa,
  nunca em turno falho, interrompido ou com chamada cancelada, nunca com uma
  pergunta sem resposta, nunca sem uma resposta final concluída, e nunca com
  menos de dois blocos antes da resposta
  (um pensamento ou uma chamada isolada já é uma row). A row é um bloco
  (`BlockKind::Work`, `crate::work`) inserido antes do trecho quando a execução
  conclui, e para cada turno concluído de uma sessão restaurada (numa só
  passada), que ganha a mesma apresentação, sem duração (as chamadas salvas não
  têm tempo). O fim do trecho é a resposta, por identidade e não por contagem:
  o prompt enfileirado que a fila consome depois não o desloca. Os blocos
  dobrados continuam no transcript e na busca: âncoras, seleção por teclado e
  busca resolvem para a row (a busca acha o texto dobrado e marca a row, Enter
  na row ou numa falha dobrada a abre, e Ctrl+Y copia o bloco em que a vista
  repousa); Ctrl+D continua listando o que o trabalho alterou, e o recibo não
  muda. ↑/↓ a partir de um bloco dobrado partem da row que o apresenta (também para
  membros de um grupo recolhido), e a barra de rolagem conta só as rows
  apresentadas: blocos dobrados não somam. Uma row vazia separa a row recolhida
  da resposta. Esta revisão
  substitui, para turnos concluídos, a regra de §15.2.1 e §21.4 de que thinking
  e tools ficam adjacentes e visíveis no turno, e acrescenta `Work` às variantes
  de §11.2.
- **Grupos pequenos dizem o que fizeram.** Um grupo recolhido de até duas
  chamadas mostra o rótulo curto de cada uma, na ordem e separados por ` · `
  (`✓ Editou src/parser.rs · $ cargo test parser · 2.4s`), de modo que grupos
  consecutivos deixam de parecer iguais. O rótulo é o verbo com o alvo, ou
  `$ comando`; um rótulo longo é cortado com `…`, e os dois cedem em direção ao piso de 14
  células antes de a contagem tomar o lugar.
  Se ainda assim não couber, se uma chamada não tem alvo, ou se o grupo tem três
  chamadas ou mais, vale a contagem de substantivos de antes. Substitui, para
  grupos de até duas chamadas, o resumo por contagem de §15.2.1 e da revisão de
  28/09/2026 (organização do turno do agente).
- **Hierarquia no grupo aberto.** O cabeçalho de um grupo aberto troca o `✓` por
  `▾` (e o `✕` do grupo só de falhas idênticas), mantendo texto e cor, e os
  membros, o que pertence a eles (detalhes, diff, saída) e os pensamentos
  intercalados descem um passo de duas células, o mesmo passo das rows de falha
  de um grupo recolhido. A quebra e a medição de altura dos membros descontam o
  passo. Substitui, em §11.4.1, os membros no mesmo eixo e glifo do cabeçalho.
- **Razão da falha.** Verificado no código de produção: `RunFailed` já põe no
  transcript, sob o texto parcial, a row `✕ <razão>` seguida de `Envie uma nova
  mensagem nesta conversa para continuar.`; o que não alimentava a razão era a
  cena `turn-failed`, que agora usa o evento. `/retry` não é oferecido ali: ele
  só retoma uma conexão pausada dentro de uma execução ativa, e o harness
  responde `Nenhuma falha de conexão está aguardando /retry` depois da falha.
  Nenhum comportamento mudou.
- **Código e citação.** A régua de código continua `│` sobre `code_bg`. Um bloco
  cercado que informa a linguagem ganha como primeira row a tag dela (`│ rust`,
  só a primeira palavra da info string, ou a primeira classe de `{.python}`,
  até 24 células medidas) em `code_rail` sobre o
  fundo do bloco, e em dim sem cor; um bloco sem linguagem e um bloco dentro de
  um item de lista não ganham a row (a tag é só a linguagem: o caminho de §19.4
  não é conhecido do bloco). A citação passa a usar a régua tracejada `┆`, em
  `secondary_text` e sem fundo: sem cor e em ANSI16, onde o fundo do código
  colapsa no preto, a régua é o que as separa. Substitui a régua `│` das
  citações da revisão de 28/09/2026 e, para citações, a régua `│` de §15.2.1.
- **Âncora do prompt.** O prompt já assenta sobre o band `user_prompt_bg` em
  largura total, cabeçalho e corpo (§2 e §21.4); o trecho de §15.2.1 que dizia
  `sem fundo elevado` estava desatualizado e é corrigido aqui. Onde o band não
  se mostra (ANSI16 e `NO_COLOR`, em que `#141414` colapsa no preto), o
  cabeçalho do prompt usa o `>` ASCII do composer em vez do `●`/`*`, que ficam
  com o agente. Nenhuma outra mensagem ganha fundo, borda ou card. Substitui, para o
  cabeçalho do prompt, o `*` sem cor da revisão de 28/09/2026 (organização do
  turno do agente).
- **Ferramenta assenta.** Quando uma chamada vai de em execução para concluída
  ou falha, o glifo e o verbo da row descem de um tom mais claro (até 55% do
  caminho ao branco) ao tom de repouso, numa curva smoothstep: tom exato em
  truecolor e 256 cores, negrito durante a janela em ANSI16 e sem cor. A
  janela é a de 249 ms que a row espera antes de entrar no grupo
  (`TOOL_GROUP_HOLD_MS`), então há um só tempo; a falha, que não espera, usa a
  mesma janela. A curva é quantizada em oito níveis e a row é remontada a cada nível, sem
  tocar outro bloco, mas os quadros vêm dos despertares de 83 ms já agendados:
  são cerca de quatro por janela. Substitui o realce em três degraus do glifo de ferramenta
  concluída.
- **Cauda do comando.** Uma row de shell em execução mostra a última linha de
  saída depois do relógio, um passo mais quieta (`muted` a 30% em direção ao
  fundo; dim em ANSI16 e sem cor): `○ $ cargo clippy · limit 600s · 5s ·
  Checking slim-tui…`. A linha vem do snapshot que o harness já publica (`<linha>
  · out N B · err M B`, no máximo a 1 Hz) e é trocada quando outra chega, sem
  nada quando `no output yet`. Ocupa só a largura que sobra, cortada numa palavra
  com `…`, nunca menos de 8 células, e a row continua uma row só; os bytes
  drenados e o resto da row não encolhem por causa dela. Refina o snapshot de
  §15.4, que listava a última linha entre os segmentos da chamada.
- **Brilho na resposta.** O texto da resposta em streaming ganha o brilho de
  chegada do pensamento: por 450 ms depois de cada conteúdo do provider, até 14
  células no fim da linha mais nova sobem do tom do texto ao verde de
  identidade e voltam ao repouso, mais fortes na borda de escrita, com a mesma
  curva contínua; as linhas já estáveis não são tocadas e o caret mantém a sua
  cor. Em 256 cores e abaixo, quatro degraus, com o pico em negrito onde os tons
  não se distinguem; com movimento reduzido não aparece. Completa a revisão de
  28/09/2026 (pensamento em streaming), que o limitava ao pensamento.

Esta revisão substitui as prescrições conflitantes de §11.4.1, §15.2.1, §15.4,
§19.4 e §21.4, citadas em cada item; os registros históricos de §1.1 e §30
continuam descrevendo o passado.

**Revisão de 04/10/2026 (leitura do pensamento):** a row de um pensamento em
streaming deixa de rastejar a cada token e passa a dizer do que ele trata. Vale
para qualquer provedor; não há chamada, timer nem altura nova.

- **Manchete no lugar da cauda.** Depois do relógio, a row mostra o título mais
  recente (`**Título**` dos resumos do OpenAI Responses, ou um cabeçalho
  Markdown); sem título, a frase concluída mais recente, sem aberturas vazias
  (`Okay,`, `So`, `Certo,`, `Então`), com inicial maiúscula e sem ponto final.
  Frases com menos de três palavras e código cercado nunca viram manchete. A
  manchete só muda quando outra fica pronta. Ela é reta, em `secondary_text`,
  e cortada numa palavra com `…`. Só os últimos 4 KiB do pensamento são lidos.
- **Cauda só enquanto nada terminou.** Sem frase concluída, a row mostra as
  palavras mais novas como antes (itálico, um passo atrás do violeta), agora
  cortadas numa palavra inteira. O brilho de chegada fica nessa cauda e no
  corpo expandido; uma row com manchete não brilha, porque não tem borda de
  escrita.
- **Varredura contínua.** O pico de `Pensando`, do nome `Slim` e o brilho de
  chegada têm posição e intensidade contínuas: em truecolor cada célula recebe o
  tom exato entre o repouso e o pico, e a luz desliza entre os ticks de 83 ms em
  vez de saltar uma célula. A borda suaviza (smoothstep sobre o halo de duas
  células). Em 256 cores, ANSI16 e sem cor continuam os quatro degraus, com o
  pico em negrito onde os tons não se distinguem. O ritmo da passagem não muda.
- **Corpo expandido legível.** Os marcadores `**` somem do corpo; linhas de
  título ficam retas e em negrito no violeta do raciocínio, o resto continua em
  itálico. Código cercado fica intacto. A medição de altura usa a mesma regra.
- **Partes do resumo separadas.** O adaptador Codex abre um parágrafo
  (`\n\n`) em cada parte de resumo depois da primeira, para que o título de uma
  parte não grude na última frase da anterior.

O spinner continua azul, como todo indicador vivo. Concluído, o cabeçalho segue
`▸ Pensou · 2.0s`, sem prévia retida. Esta revisão substitui, na revisão de
28/09/2026 sobre o pensamento em streaming, a cauda como único conteúdo da row e
a varredura descrita apenas em quatro passos.

**Revisão de 03/10/2026 (organização, minimalismo e agrupamento):** a mesma
informação aparecia em dois ou três lugares. Cada dado passa a ter uma fonte só,
e o que é do mesmo assunto fica junto.

- **Estado da execução no rodapé.** A ActivityRail deixa de ser uma row própria
  acima do composer: seu conteúdo (indicador, fase ou `execução Ns`, idade sem
  progresso, orçamentos perto do limite) é a última row do rodapé, seguido dos
  controles que couberem. O controle vence a fase quando falta largura. A row
  liberada vai para o transcript.
- **Um jeito de parar por vez.** Em execução o rodapé mostra `Esc parar`;
  depois do primeiro Esc, `Esc forçar`. `Ctrl+C` continua cancelando, mas sai do
  rodapé. A preparação de prompt mostra `Esc cancelar preparação`.
- **Execução concluída fica no recibo.** O rodapé só mantém o desfecho quando
  ele pede ação (interrompida, falhou ou tarefas pendentes). Ocioso, mostra
  `/ comandos · Shift+Tab modo · Ctrl+C sair`.
- **Placeholder sem atalhos.** `Próxima tarefa…` ocioso e
  `Próxima mensagem (vai para a fila)…` em execução.
- **Fila.** A contagem fica na row do transcript (`2 na fila · …`); a borda do
  composer mantém só o que pede ação (`fila pausada · /queue resume`,
  `Enter enfileira`).
- **Todo compacto sem divisória.** A divisória só separa o dock expandido;
  plurais corretos (`1 bloqueada`, `2 bloqueadas`).
- **Rows de ferramenta.** Um comando lê como ele mesmo: `✓ $ cargo test`,
  `✓ ! cargo test` para o shell do usuário, sem `Executou`/`Executando`. O
  membro expandido não mostra o `ToolCallId` nem prévia que só repete o alvo.
- **Falhas entram no grupo.** Chamadas concluídas consecutivas agrupam mesmo
  quando alguma falhou, desde que haja ao menos um sucesso. O grupo recolhido
  mantém uma row por falha, um passo para dentro, com `×N` para repetições
  idênticas. Quando a mesma chamada passa depois no grupo, a row encolhe para
  `✕ $ cargo test · exit 101 · depois passou`, com o `✕` recuado. Falhas sem
  sucesso no trecho continuam com a row própria ou de falhas idênticas.
- **Pensamento em uma row.** Em streaming, `⠋ Pensando · 3s · …últimas
  palavras`: a cauda vai na mesma row, em itálico um passo atrás do violeta,
  cortada pela esquerda, e o brilho de chegada ilumina o fim dessa row (a
  revisão de 04/10/2026 põe a manchete do pensamento no lugar da cauda).
  Concluído, `▸ Pensou · 2.0s` (`Pensou ×N` quando agrupado), sem prévia retida:
  pensamentos consecutivos agrupam assim que terminam. O texto completo continua
  em Enter.
- **Detalhes com abas.** Alterações, Atividade, Sessão e Diagnósticos são abas
  de um painel só; `←→` alternam, e Ctrl+D/J/R/G abrem direto na sua aba. Painel
  estreito mostra só a aba aberta e a posição (`Diagnósticos 4/4 ←→`). `/jobs`
  continua uma overlay própria, por ter controles de processo.
- **Overlays filtráveis.** Comandos, Modelo, Retomar e Voltar levam o filtro no
  título (`Comandos · api`, `digite para filtrar` quando vazio), sem row
  própria.
- **Seletor de modelos.** Título `Modelo`. Cada provedor é um cabeçalho de
  seção com régua e a contagem de modelos do grupo (`▾ OpenAI Codex ──── 4`);
  os modelos ficam um passo para dentro, com `●` no ativo. A coluna da direita
  diz uma coisa só: na linha focada, o esforço como medidor sobre os níveis
  que o modelo oferece (`▰▰▰▱ High`, ASCII `###-` sem cor); no modelo ativo,
  o esforço em uso; numa busca, o provedor de cada resultado. Uma régua separa
  a lista do detalhe: nome, `id · provedor`, e depois `contexto 256k · saída
  32k · imagens · velocidade Normal · só nesta sessão`. Sobre um cabeçalho, o
  detalhe descreve o grupo (`OpenCode Go · 25 modelos`, `Enter expande o
  grupo`). A posição conta só modelos (`1/4`). A linha `Atual:` saiu.
- **Jobs.** Sem `exit=`: o estado diz o desfecho e o código só aparece quando
  não é zero (`falhou · exit 2`). A overlay da lista e a confirmação ocupam só
  as rows necessárias; `1 job`.
- **Paleta.** Grupos por assunto: ajuda; conversa (`/resume`, `/rename`,
  `/rewind`, `/compact`); execução (`/model`, `/model --default`, `/mode`,
  `/image`, `/queue`, `/retry`); conta e integrações (`/login`, `/logout`,
  `/mcp`); detalhes (`/diff`, `/activity`, `/session`, `/diagnostics`, `/jobs`).

Correção de comportamento descoberta na revisão: um `↑` vindo do live edge pula
a row em branco que não pode ser âncora, e o `↓` seguinte parava uma row antes
do fundo. Agora uma descida cuja âncora já resolve no fundo volta ao live edge.

Esta revisão substitui as prescrições conflitantes de §11.4, §11.4.1, §14.1,
§14.4, §14.5, §15.1, §15.2.1, §15.4, §17.2 e §21, e as revisões anteriores
deste capítulo sobre ActivityRail, cauda de duas rows do pensamento, prévia
retida e falhas sempre em row própria. Os registros históricos de §1.1 e §30
continuam descrevendo o passado.

**Revisão de 28/09/2026 (pensamento em streaming):** o cabeçalho e o resumo de
um pensamento em curso ganham quatro cuidados, todos só de estilo. Nada muda de
lugar, nenhum texto espera, e não há timer novo.

- **Varredura no rótulo.** Um destaque de quatro passos, do violeta de repouso
  (um tom abaixo de `reasoning_accent`) até um marfim arroxeado, percorre as
  oito células de `Pensando`, uma célula a cada dois ticks (a cada tick em
  rótulos longos), com duas células de halo e uma pausa antes de recomeçar. Isso
  dá cerca de dois segundos por passagem. O relógio ao lado nunca é varrido.
  Sem cor, o pico é negrito. Movimento reduzido mostra o rótulo parado em
  `reasoning_accent`.
- **Um indicador só.** Spinner e varredura são o mesmo indicador do cabeçalho.
  Quando o cabeçalho sai da tela, a ActivityRail assume o spinner e passa a
  varrer o rótulo `Pensando` no lugar dele. Nunca os dois ao mesmo tempo.
- **Relógio em segundos inteiros** enquanto o pensamento roda (`Pensando · 3s`,
  nada no primeiro segundo), como o relógio de uma ferramenta. A casa decimal
  só aparece depois de concluído, quando a duração é medida.
- **Duas linhas do resumo.** A mais antiga fica um passo atrás: `reasoning_accent`
  misturado 25% com o fundo, ou `DIM` em ANSI16 e sem cor. O olho segue a mais
  nova.
- **Brilho na borda de escrita.** Por 450 ms depois de cada conteúdo do
  provider, até 14 células no fim da linha mais recente sobem do violeta ao
  pico, mais fortes na borda onde o texto está sendo escrito, e voltam ao
  repouso. É o que mostra que o pensamento continua chegando quando ele vem em
  rajadas, já que o resumo não tem caret. Precisa do clock de movimento e não
  aparece com movimento reduzido.

A revelação gradual do texto continua descartada: o brilho ilumina palavras que
já estão na tela, não as atrasa. O rótulo em streaming deixa de usar
`secondary_text` e passa a `reasoning_accent`, como o pensamento concluído.

**Revisão de 28/09/2026 (sinais de vida e movimento):** cinco mudanças, sem
timer novo. Os sinais usam o clock de 83 ms que já roda durante execução ou
streaming, ou o tick de status de 1 Hz. Parado, continuam zero ticks.

- **`NO_COLOR` não é movimento reduzido.** Antes, `NO_COLOR` desligava toda
  animação. Agora ele só retira matiz: o spinner vira `| / - \` (quatro quadros,
  um a cada dois ticks) e o cabeçalho Thinking continua animando. Só a
  preferência de movimento reduzido para o movimento.
- **Preferência de movimento.** `SLIM_REDUCED_MOTION=1` ou `=0` decide sempre.
  Sem a variável vale a opção de efeitos de animação do Windows
  (`SPI_GETCLIENTAREAANIMATION`). Se o sistema não responder, o movimento fica
  ligado.
- **Ferramenta em execução.** A row mostra segundos inteiros (`12s`, `1m05s`) no
  mesmo lugar em que a duração aparecerá ao concluir, sem nada no primeiro
  segundo. Em um lote paralelo cada chamada tem o relógio da sua própria
  partida. É texto, não animação: movimento reduzido mantém.
- **Caret de streaming.** Pisca a cada seis ticks (498 ms) e, depois de 2 s sem
  conteúdo do provider, fica fixo e esmaecido (`muted`) até chegar conteúdo.
  Isso antecede em alguns segundos o aviso textual da rail. A célula é reservada
  nas duas fases, então o texto nunca se move. Movimento reduzido não mostra
  caret.
- **Espera de retry e de cancelamento.** O marcador avança uma vez por segundo
  (quatro quadros do braille, ou ASCII sem cor), no tick de status, sem ligar o
  clock de movimento. Ele substitui o `↻`/`!` estático, e o rótulo e a cor
  continuam dizendo qual espera é. Movimento reduzido mantém o marcador antigo.

Correções de texto neste documento, que descrevia o que o código não faz: o
spinner é o braille de dez quadros, um por tick de 83 ms, não `◒◓◑◐` nem um pulso `○/●`; o
composer não pulsa; e a célula do cabeçalho Thinking anima no transcript, uma
só por vez, no lugar do spinner da rail. Esta revisão substitui as prescrições
conflitantes de §15.4 e §21.4.

**Revisão de 28/09/2026 (marcadores e cores por caso):** o transcript usava
poucos matizes e três cinzas quase iguais (`secondary_text`, `thinking_accent`
e `muted` ficam entre 1,19:1 e 1,49:1 de contraste entre si, medidos sobre os
valores do tema). Pensamento, verbo de ferramenta, metadado e aviso liam como
um cinza só, e só o formato do glifo os separava. Cada matiz passa a ter um
significado: verde é identidade e mudança aplicada, azul é navegação, foco e
atividade em curso, violeta é raciocínio e planejamento, âmbar é interrupção, e
vermelho é falha. O cinza fica para o resto. O violeta é o token novo
`reasoning_accent = #A99FD6`, com a claridade do `secondary_text`, de modo que
pensamento se separa de ação por matiz, não por brilho. Ele degrada para
magenta claro em ANSI16 e para um índice distinto do azul em 256 cores.

- **Marcador do turno:** o `●` de `● Slim` é o estado do turno. Verde durante e
  depois de um turno bem-sucedido, âmbar quando interrompido, vermelho quando
  algum trecho falhou. O nome `Slim` continua neutro nos dois casos, para não
  emprestar cor de aviso à identidade.
- **Pensamento:** marcador `▸`/`▾`, rótulo e corpo em itálico usam
  `reasoning_accent` depois de concluído. Enquanto transmite, o marcador mantém
  o azul dos indicadores vivos. H3 continua em `thinking_accent`.
- **Ferramentas concluídas:** o efeito da chamada define o peso da row. Leitura,
  busca, listagem e ferramentas não nativas recuam: `✓` e verbo em `muted`.
  Comando (`shell`) sobe o verbo para `secondary_text`, mas mantém o `✓` neutro.
  Edição (`patch`, `write`) recebe `✓` em `success` e verbo em `secondary_text`.
  Só uma mudança aplicada ganha o `✓` verde, e o `+N -M` já colorido reforça a
  leitura. Um grupo dobrado assume o peso da chamada mais forte que contém.
  Falha, cancelamento, execução e histórico não mudam. Sem cor, os glifos ASCII
  continuam iguais e o tipo da chamada segue no verbo.
- **Modo de operação:** no rodapé, `Auto` permanece neutro, `Read-only` usa
  `accent`, `Plan` usa `reasoning_accent` e `Code` usa `warning` (âmbar; `tool_accent` coincide com o texto secundário de Auto). O nome continua em negrito nos casos
  destacados, então a leitura não depende do matiz. A ênfase de 249 ms de uma
  troca recente continua valendo.

Não há animação, timer, largura ou altura novos nesta revisão, só estilo. Ela substitui as
prescrições conflitantes de §21.3 sobre o uso de `thinking_accent` no
raciocínio e as anteriores que deixavam toda ferramenta concluída em `muted`,
sem distinguir o efeito da chamada.

**Revisão de 28/09/2026 (organização do turno do agente):** a resposta do
agente passa a ter um dono e uma grade. `● Slim` abre o lado do agente no
primeiro que ele emitir depois do prompt, seja pensamento, ferramenta ou
prosa, no mesmo canal (coluna 2) do `● Você`, com o mesmo marcador (`*` sem
cor). Antes, o cabeçalho só aparecia no primeiro trecho de prosa, e o pensamento
e as leituras iniciais ficavam sem dono acima dele. Todo texto do transcript
começa na coluna 4: prompt, prosa do agente, texto de ferramenta e pensamento.
Só marcadores (`●`, `✓`, `✕`, `▸`, `○`) vivem no canal das colunas 2–3. A prosa
do agente sai da coluna 2, e sua largura de quebra é `largura − 5` (recuo de
quatro células e a célula do caret). Entre o prompt e o cabeçalho há sempre uma
única row vazia, a que já termina o prompt. Antes eram duas quando a resposta
abria com texto e uma quando abria com trabalho. O cabeçalho só acrescenta uma
row vazia própria quando o bloco anterior não é um prompt. Uma row vazia ainda
separa prosa de trabalho nos dois sentidos, agora também entre o trabalho que
abre o turno e a primeira prosa. Sem prompt anterior (transcript avulso), só a
prosa abre cabeçalho, como antes.

Grupos de ferramentas concluídas passam a ser uma contagem de substantivos, uma
por tipo e sempre nesta ordem: `3 leituras, 1 busca, 2 edições, 1 comando`. Eles
não misturam mais verbos e contagens, como `Editou, Executou 1 comando`.
Ferramentas de outro nome mantêm `nome ×N`, e as frases de atividade em curso
(`Lendo · 2 chamadas`) não mudam. Citações (`>`) mantêm a régua `│` na mesma row
do texto e em toda row quebrada, e parágrafos da mesma citação dividem uma régua
separados por uma row só com a régua. Antes o parser emitia uma régua isolada,
uma row vazia e o texto sem régua. Esta revisão substitui as prescrições
conflitantes de §15.2.1 e §21.4, do refinamento de agrupamento de 12/09/2026 e
da revisão de 26/09/2026 sobre a row de respiro do primeiro trecho.

**Revisão de 02/10/2026 (agrupamento e detalhes progressivos):** permanece um
único dono `● Slim` por turno. Ferramentas agrupam apenas trechos consecutivos;
prosa e chamadas preservam a ordem do transcript. Abrir o grupo revela os
membros, sem abrir nem buscar seus outputs. `↑↓` navegam pelas linhas e Enter
no membro abre seu conteúdo ou solicita a próxima página; Enter no cabeçalho
recolhe o grupo. Pensamentos concluídos entre chamadas ficam acessíveis na
expansão. Alturas e âncoras medem todas as linhas efetivamente apresentadas,
incluindo outputs, diffs e pensamentos abertos.

O Todo começa compacto; atualizações preservam a preferência manual. Seu resumo
mantém a contagem de bloqueios antes do título da tarefa ativa. Textos de fila
consecutivos ficam sob uma linha recolhível, com acesso ao texto integral por
Enter; a contagem e a pausa continuam no composer. Os blocos, o FIFO, os comandos
de edição/remoção e o journal não mudam. `/` e Ctrl+P compartilham categorias e
ordem de navegação; cabeçalhos não selecionáveis contam para a janela visível.
Prefixos, habilidades e o comportamento de Tab/Enter permanecem preservados.

**Revisão de 27/09/2026 (menus e seleção de modelo):** a navegação usa azul
frio (`accent`/`border_focus = #8AADD4`) e seleção textual azul-cinza
(`#303842`); menus mantêm o fundo neutro `#2A2A2A`. Verde fica para
identidade, sucesso e diffs positivos. A paleta
de comandos pesquisa nome e descrição sem distinguir maiúsculas, apresenta
descrições e atalhos em colunas responsivas e preserva o rascunho do composer
ao executar um comando. O seletor de modelos conserva sua altura enquanto o
filtro muda, omite cabeçalhos dos resultados filtrados e foca o primeiro
resultado acionável. No painel, `←/→` ajustam o esforço disponível, Tab alterna
Normal/Rápida somente para Codex e Enter confirma modelo, esforço e velocidade
em conjunto. Espaço recolhe grupos apenas sobre cabeçalhos sem filtro; nos
outros casos participa da busca. Atualizações de catálogo preservam o foco por
provedor e ID; se o item desaparecer, Enter exige nova escolha. O foco dos
menus recebe 166 ms de ênfase de fundo após interação, sem deslocar texto;
reduced motion mostra diretamente o estilo estável. Esta revisão substitui as
prescrições conflitantes de §§7.4.1, 10.3, 21.3 e 21.4.

**Revisão de 26/09/2026, fase 1 da revisão visual solicitada pelo usuário:**
profundidade por superfície em vez de cor. A faixa do usuário usa
`user_prompt_bg = #141414` em toda a largura da conversa (label e texto; a row
de respiro seguinte fica fora da faixa). Blocos de código e code inline usam
`code_bg = #141414`; code inline passa a texto marfim sobre essa superfície, e
em ANSI16/no-color mantém `tool_accent` porque a superfície colapsa no preto.
Headings deixam o verde: H1 marfim em negrito sublinhado, H2 marfim em
negrito, H3 em `thinking_accent`. Links usam azul frio `#8AADD4`, e o foco do
composer usa verde contido `#4F7D5A` (LightGreen em ANSI16). Verde vivo fica
para sucesso, identidade `Slim` e atividade. Dentro de um turno, uma row de
respiro separa prosa do assistente de ferramentas/pensamento, nos dois
sentidos. A row deriva dos vizinhos no layout (`transition_gap`), sem estado
por bloco. Pensamento e ferramentas continuam adjacentes entre si. Com a
conversa iniciada e o composer vazio e focado, um placeholder muted informa a
ação disponível (tarefa ou fila). Âncoras de scroll medem o offset a partir do
conteúdo do bloco; rows vazias iniciais resolvem para o bloco seguinte, e
Up/PageUp as atravessam. Isso corrige o travamento de Up acima de prompts de
usuário. Esta revisão substitui `#242319` e as prescrições de §19.5 sobre
headings e code inline.

**Revisão de 26/09/2026, fase 2 (rows de ferramenta):** cada row lê como
verbo + alvo + desfecho, por exemplo `✓ Editou src/lib.rs · +2 -1 · 8ms` e
`✕ Executou $ cargo test · exit 101 · 4.2s` (regras em §11.4). A projeção do
evento `ToolStarted` acrescenta `+N -M` ao resumo do `patch`
(`slim_core::tools::edit_line_stats`), sem campo novo na API. O resumo de
argumentos passa de 48 para 120 caracteres; a row continua ajustada à largura
do terminal. A superfície textual (`view_model`) usa os mesmos verbos. O diff
inline do `patch` fica fora desta revisão: a TUI não recebe o conteúdo das
edições, e isso exige um evento novo no bridge.

**Revisão de 27/09/2026 (diff inline do `patch`):** o core emite
`EventKind::ToolEditApplied` entre o `ToolOutput` e o `ToolFinished` de um
`patch` bem-sucedido, com os hunks já redigidos (linhas inteiras, sem fim de
linha, posições no arquivo final). A projeção gera `UiEvent::ToolDiff`, e o
bloco guarda o diff. O corpo expandido mede e desenha o mesmo texto (diff e
depois a saída materializada), com a regra de §11.4. A row recolhida não muda.
Expandir não depende de handle de conteúdo. Sessões restauradas não
reconstroem o diff.

**Revisão de 26/09/2026, fase 3 (pensamento e atividade):** pensamento e
prompt do usuário quebram por palavra (§19.2). A mesma função produz desenho,
medição e a prévia incremental do pensamento, cuja origem continua estável: só
a última row muda quando chega texto. O corpo do pensamento (prévia e
expandido) usa itálico em `thinking_accent`. Com o cabeçalho Thinking visível,
a ActivityRail não repete o tempo da fase; mostra `execução Ns` quando o total
da execução difere, e nunca começa com separador solto. A revelação gradual
do streaming foi avaliada e não adotada, porque esta seção proíbe atraso
artificial de texto.

**Revisão de 26/09/2026, fases 4 e 5 (overlays e infraestrutura):** modais
centralizados (paleta, modelo, esforço, login, MCP) esmaecem tudo atrás deles
para o token `backdrop` e removem o negrito, preservando os fundos (faixa do
usuário, code, diff); sem cor, usam `DIM`. Grupos da paleta ganham uma régua
até a borda do modal. A lista de `/` tem a largura do composer, sem borda
inferior, e fica apoiada na borda superior dele, com a borda `border_focus`,
os nomes em coluna e a descrição de cada comando. Cada frame é delimitado por
synchronized output (§22.2). Uma revisão visual manual gera HTML pelo
renderer real (§28.3).

**Revisão autorizada em 15/09/2026 — feedback e estabilidade:** as regras abaixo
substituem prescrições conflitantes das seções históricas deste documento.
Atividade considera todas as chamadas ainda abertas por lote e ID; preparação,
admissão e execução são estados distintos quando o evento os comprova. Retry
usa campos tipados e contagem regressiva; silêncio é idade de conteúdo/progresso
observado, nunca diagnóstico automático de travamento. Cancelamento distingue
pedido, procedimento iniciado e desfecho terminal. A fila pausa após interrupção
explícita, preserva mensagens e oferece retomada, edição e remoção deliberadas.
O composer informa a ação de Enter; posições da fila começam em 1.

Pensamento recolhido acompanha as duas últimas linhas visuais com origem estável,
cache incremental por bloco/largura e segmentação Unicode. O fim muda o marcador
imediatamente; a prévia pode permanecer até a próxima fronteira visual, sem
simular atividade nem animar altura. Tempos de bloco são observados por eventos;
histórico sem timestamps não ganha duração estimada. Com o cabeçalho visível,
ele recebe o tempo do pensamento, e a barra reserva o tempo total/idade de dados.
A classificação do raciocínio é preservada somente quando conhecida pelo adapter.

A superfície compartilhada usa toda a largura do terminal, mantendo
o composer contornado e a paleta preta/marfim/verde. Rodapé usa tons secundários;
ferramentas recolhidas conservam alvo e resultado disponíveis. Soma de tempos
de chamadas é identificada como acumulada, nunca como duração real do lote.
TODO respeita recolhimento manual e prioriza bloqueadas/pendentes. Só uma
notificação transitória ocupa o viewport; histórico conserva o texto completo.
Seleção antiga sobrevive a conteúdo alheio quando suas células não mudam.
Perguntas distinguem foco único e resposta; aprovações só permitem decidir com
conteúdo acessível. Inspetores guardam cronologia limitada e operações de alteração.

A interface usa português, preservando comandos, modelos e conteúdo do agente.
Confirmações de estado podem receber 249 ms de ênfase localizada: estado e controles
mudam imediatamente, sem animação de geometria, texto artificial ou novo loop.
Movimento reduzido mostra o estilo final; permanece o agendamento orientado a
eventos com indicador nominal de 83 ms e coalescimento de deltas em 16 ms.
Resumo de execução registra duração/desfecho observado, sem afirmar que o objetivo
do usuário foi comprovadamente resolvido.

**Revisão de largura em 16/09/2026, por solicitação do usuário:** a superfície usa
toda a largura disponível do terminal, compartilhada por conversa, atividade,
composer e footer. O inspector docked divide esse espaço com a conversa,
sem limitar a largura total do workspace. O composer mantém seu box e edição multilinha;
modelo/esforço/contexto passam para o footer alinhado à esquerda, com duas rows
no estado comum em altura >=12 e uma nos tamanhos menores. Metadados degradam
antes de cancelamento, acesso ao login e retorno ao live edge.

Welcome é curto, alinhado à esquerda e próximo da entrada. Texto, estados e
contadores vêm dos eventos existentes; chamadas de ferramentas não representam
contagens de arquivos distintos. Tabelas que excedem a largura disponível usam
campos empilhados com conteúdo integral. Detalhes continuam expansíveis.

A revisão de 14/09 também mantém seleções de menus visíveis, dá rolagem própria
aos inspetores e prioriza a consulta editada sobre os atalhos da busca. O
composer usa quebra visual sem modificar o payload enviado (§15.3).

Polimento complementar autorizado em 14/09: a roda do mouse atua no inspetor
sob o ponteiro, sem deslocar a conversa; overlays modais não deixam a roda
rolar o conteúdo oculto. Métricas de navegação reutilizam a projeção existente,
respeitando largura, conteúdo e capacidades de cor. A seleção dos menus de
modelo, esforço, login e comandos preenche a linha com fundo neutro distinto
(`#2A2A2A` sobre `#181818`), mantendo `>` e
negrito como indicação independente da cor. Em ANSI16, o foco usa DarkGray para
continuar distinto da superfície preta; sem cor, preserva marcador e negrito.

A paleta usa superfícies pretas neutras, texto marfim, metadata legível e
verde funcional. O indicador de atividade muda somente uma célula sobre o
clock de 83 ms; etapas concluídas permanecem
estáticas e discretas. Reduced motion congela o indicador, mantendo estados e
elapsed; idle continua sem timer periódico. Não há atraso artificial de texto.

O item ativo do TODO usa marcador estático; o indicador contínuo fica no
Thinking visível ou na ActivityRail. Notificações transitórias recebem realce
de peso por 249 ms e então retornam ao estilo normal, sem mover texto. O modo
de movimento reduzido exibe o estilo final imediatamente. Esse feedback agenda
somente sua transição e expiração; sem atividade ou aviso, não há ticks.

Refinamento de agrupamento (12/09/2026): os trechos do agente entre mensagens
efetivamente enviadas pelo usuário compõem uma única resposta visual. Somente
o primeiro trecho abre com uma linha de respiro e o cabeçalho `Slim`, verde
discreto em negrito. Continuações permanecem na ordem original, intercaladas
com ferramentas e pensamento, sem repetir o cabeçalho. Rascunho e mensagem
enfileirada não abrem outro grupo. O cabeçalho permanece durante streaming e
após a conclusão; interrupção ou falha de um trecho permanece indicada no
cabeçalho do grupo. O agrupamento não altera blocos nem histórico durável. A faixa
do usuário usa `user_prompt_bg = #242319`, mais próxima da superfície.

Polimento do pensamento: o único indicador animado fica no cabeçalho Thinking
quando esse cabeçalho está visível, e na ActivityRail nos demais casos. A
superfície sem o pulso permanece estática. Pensamento concluído usa chevron
`▸`/`▾` para indicar recolhido/expandido, com hint de Enter apenas selecionado.
Preview e corpo expandido alinham sob o texto do cabeçalho. Reduced motion,
ausência de cor e overlays congelam o pulso; nenhuma duração por bloco é inferida.
Quando o cabeçalho Thinking está visível e a fase atual é Thinking, a ActivityRail
não repete seu nome, indicador nem o tempo da fase (já no cabeçalho): mostra
`execução Ns` somente quando o total da execução difere dele, além de orçamentos reais,
sem alterar a altura do layout. Fora da viewport, o indicador e o nome voltam
à ActivityRail. Outras fases mantêm seu nome real e indicador estático se o
cabeçalho ainda estiver visível. `AwaitingProvider` aparece como `Waiting for provider`, sem
afirmar que o modelo está emitindo raciocínio. A animação não invalida as linhas
estáveis do corpo; um draw por evento consome os marcos de animação/status já
pintados, evitando solicitar imediatamente o mesmo frame. O índice de alturas e o
memo do grupo de tools mudam de época só quando o conjunto de tools dentro da
janela de 249 ms muda; frames do spinner, a 83 ms, não reconstroem o transcript.

Experiência de uso (revisão de 2026-09-28). Cinco lacunas fecham sem chrome
novo e sem tocar as garantias de segurança do core.

*Presença desde o envio.* Do `UserMessageAdded` até o primeiro bloco do agente, o
transcript mostra `● Slim` logo abaixo do prompt, com o nome varrendo como no
pensamento (marcador verde fixo, varredura só nas quatro células de `Slim`). O
cabeçalho ocupa a mesma linha que o primeiro bloco do agente ocupará, então nada
salta quando ele chega; run que termina sem saída do agente o remove. Não é um
bloco: é a flag `awaiting_agent` do último bloco `User`, ligada durante a run e
limpa por um epílogo de `apply_event` quando existe saída do agente ou
`!working`. Sessão restaurada não a ganha. Reduced motion e `NO_COLOR` mantêm o
nome parado.

*Recibo de fim de turno.* Run concluído ou interrompido que alterou arquivos ou
rodou comandos fecha o turno com `BlockKind::Receipt`: uma linha imutável na
coluna do texto, como `✓ 3 arquivos · +42 -7 · 2 comandos · 6s   Ctrl+D`. O
marcador é `✓` verde (muted se nenhum arquivo mudou), `✕` vermelho se o último
comando falhou e `■` âmbar com `interrompido` quando a run foi interrompida.
`+N` usa `diff_add`, `-M` usa `diff_remove`, `~` marca limite inferior (um `write`
não carrega diff). Nada mudou e nenhum comando rodou, ou a run falhou: sem
recibo. É derivado dos blocos do turno (arquivos distintos por `edit_diff.path`
ou `path=`, comandos e falhas pelo lifecycle), sem acumulador de eventos, e não
existe em sessão restaurada. Ctrl+D lista `+N -M` por arquivo. Uma ferramenta
após o recibo (um `!comando`) ganha a linha de respiro do turno encerrado.

*Entrada.* `↑`/`↓` recuperam prompts enviados (100 no máximo, sem duplicata
consecutiva) quando o composer está vazio no live edge, sem popup, overlay ou
modal; edição ou `Esc` sai do modo recall e o rascunho anterior volta quando
`↓` passa do mais recente. A navegação de blocos por `↑` sai do live edge:
`PageUp` fixa a viewport e daí `↑`/`↓` navegam como antes. Um token que começa
com `@` no rascunho abre, sobre o composer, o mesmo dropdown do `/` com arquivos
do workspace: subsequência sem distinção de caixa, bônus para o nome do arquivo e
para o prefixo, no máximo 500 candidatos, nome em destaque e diretório apagado.
`↑`/`↓` navegam, `Tab` ou `Enter` completam (Enter nunca envia), `Esc` fecha,
e um `@` dentro de colagem ou colado a um chip não abre nada. O `@caminho` é
texto literal do rascunho; ao enviar, o host relê o texto, resolve cada token que
nomeia um arquivo regular dentro do workspace e anexa o conteúdo (até 8 arquivos,
256 KiB cada, 1 MiB no total; binário, nome de segredo como `.env`/`*.pem`,
caminho fora do workspace ou limite excedido recusam o prompt inteiro e preservam
o rascunho). O transcript mostra `[arquivo · caminho · tamanho]` sob o prompt.
`@override` ou `a@b.com`, que não nomeiam arquivo, continuam texto. Um rascunho
que começa com `!` (e não `!!`) roda o comando no shell do workspace **somente
no modo Auto**, pela mesma ferramenta `shell` do agente (portanto com o mesmo
gate de modo, confinamento e cancelamento; `Esc` cancela). Aparece como bloco
`shell` com `! comando`, a saída fica expansível, e até 8 KiB dela seguem como
contexto no próximo prompt (`[shell · comando]`) para o agente saber o que o
usuário fez. Um por vez, nunca durante run ou preparação, nunca enfileirado; nos
modos Plan e Read-only é recusado e o rascunho fica.

*Sessões.* `/resume` abre uma lista das sessões do workspace (título ou primeira
mensagem, idade relativa, tamanho, `atual`/`em uso`) com filtro por termos; o
foco inicial é a primeira sessão que pode ser retomada, então Enter logo após
abrir equivale ao antigo `/resume`. A sessão aberta e a trancada por outro
processo são recusadas no lugar. `/rename TÍTULO` nomeia a sessão (`--clear`
remove o nome) em um arquivo `.meta.json` ao lado do `.jsonl`; o nome lidera o
rail (`SLIM · nome · diretório`). `/rewind` lista os turnos concluídos, do mais
recente ao mais antigo (`volta N turnos`); confirmar cria uma **nova sessão**
com a conversa até antes daquele turno, troca para ela e devolve o prompt
removido ao composer. A sessão original permanece intacta e continua na lista.
Só a conversa volta: arquivos alterados não são restaurados, e o painel diz isso.
Os três exigem run inativa.

*Progresso de chamada longa.* Enquanto o modelo escreve os argumentos de uma
chamada grande, a ActivityRail mostra `Preparando edição · 4,2 KB` (nome da
ferramenta e bytes recebidos), sem reiniciar o relógio da fase: o tamanho muda no
lugar, o timeline não ganha uma entrada por KiB, e outra ferramenta abre fase
nova. Medido com um SSE segurado por 1,5 s (`crates/slim-core/tests/provider_tool_progress.rs`),
antes desta revisão o `PreparingTool` só chegava **ao fim do stream**, porque o
`ProviderEventRedactor` retém todo evento de chamada até `Stopped`. A retenção
não mudou: o redator agora só conta bytes dos argumentos e emite um
`ProviderEvent::ToolCallProgress { name, bytes }` sem conteúdo, com o nome já
redigido, na primeira vez que o nome aparece e a cada 1 KiB de crescimento. O
conteúdo da chamada, os eventos que o carregam e o portão de segredo em `Stopped`
ficam como estavam; o evento de progresso nunca é capturado em cache nem
reexibido. O normalizador o entrega como `ProviderPhase::PreparingTool` com
`detail = "<nome> · <tamanho>"` por evento transitório (fora do journal), então
nenhum contrato de `EventKind`/`UiEvent` muda.

Esta revisão substitui as prescrições conflitantes de palette
fria, welcome centralizado e modelo no contorno do composer descritas no
checkpoint histórico abaixo. Os testes de interação e lifecycle permanecem
obrigatórios; expectativa visual deve seguir esta revisão.

Revisão de 2026-09-04: evolução contida do Slim, usando o Pi como referência de
simplicidade operacional, sem reproduzir sua aparência. A conversa mantém a
prioridade; identificação da sessão e metadados ficam neutros. A ActivityRail
mostra fase, tempo e o que o agente está fazendo; omite turn/reads/edits abaixo
de 80% do limite e deixa o atalho de cancelamento no footer. Saídas expandidas
usam `secondary_text`, pois são conteúdo consultado, não apenas metadata.
Nomes longos de modelo recebem elipse
antes de desaparecer; esforço e modo permanecem legíveis. Sem novos timers,
configurações, dependências ou cards.

Este refinamento substitui as prescrições cromáticas conflitantes abaixo:
`muted = #828A94`, `accent = #7DCFFF`, `border_focus = #4B7891` e
`composer_bg = #0D1014`. Verde Slim continua nos sucessos e H1. Em ANSI16,
avisos usam amarelo e erros vermelho claro; informação azul/ciano usa variantes
claras para leitura sobre o fundo escuro. Cores dependem da paleta do terminal.

A referência primária é a linguagem visual do **Universe TUI/Grok Build**:
profundidade por surfaces near-black, prompt elevado, composer contornado,
headings coloridos, metadata discreta, scrollbar, progress rail e motion de
atividade. A referência secundária é a energia operacional do **OpenCode**:
rails mais expressivas, foco forte e progresso evidente, sem copiar seu excesso
cromático ou densidade de status.

Proporção normativa: **80% contenção da primeira referência, 20% energia da
segunda**.

Para componentes individuais, **termcn é a principal referência de polimento**.
Ele não entra como dependência: seus componentes React/OpenTUI são estudados e
portados seletivamente para widgets Rust controlados sobre Ratatui. Tokscale
orienta padrões já comprovados em Ratatui; Critique orienta diff/responsividade;
OpenTUI orienta primitives e keymaps, não o runtime do Slim.

Preservar:

- transcript denso e legível, sem cards em cada mensagem;
- verde Slim como destaque funcional de identidade, não como cor dominante;
- azul frio reservado para headings, links e informação estrutural;
- warning/error somente para estado semântico;
- metadata e shortcuts discretos;
- foco visual forte no composer e atividade corrente.

Evitar:

- fundo uniforme sem hierarquia;
- laranja ou verde em toda metadata;
- rails grossas em todos os blocos;
- múltiplas status rows repetindo a mesma informação;
- animação de tela inteira ou motion que dificulte leitura;
- boxes em cada mensagem, canto decorativo ou chrome sem função.

A profundidade vem de superfícies discretas: `background`, `surface`,
`surface_alt` e overlays. O pulso fica no cabeçalho Thinking visível ou na
ActivityRail, nunca nos dois; há também o caret do streaming. O foco do composer
permanece estático. O conteúdo textual não recebe animação de deslocamento.

