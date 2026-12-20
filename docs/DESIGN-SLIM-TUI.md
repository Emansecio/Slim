# DESIGN-SLIM-TUI — especificação completa da interface terminal do Slim

> **Status de implementação:** fundação M0–M2 executada conforme os slices do
> tracker histórico (`history/AUDIT-SLIM-TUI-TRACKER.md`). O binário tem reducer único normativo,
> scrollback virtualizado e navegável, surfaces estratificadas da paleta §21.3,
> lanes bounded com coalescer no caminho real, tool blocks tipados agregados,
> rails operacionais, composer adaptativo, command palette, motion semântico,
> property/fault/golden tests e benchmark com gate. O Slim Durable Harness v2
> concluiu as Etapas 8–10, incluindo resume headless/TUI, observabilidade e
> capability bridge durável para Skill/MCP/child/Todo/Plan/Goal. Pendências
> principais: PTY/ConPTY E2E em console físico, caches Parse/Layout dedicados
> (o WrapCache cobre alturas), Plan/Goal na TUI (Todo dock já recebe
> `TodoChanged`), métricas exportadas e a matriz física Windows. Inspectors,
> busca, cópia, anexos, code/diff e picker responsivo estão integrados. O detalhamento factual está na
> seção 1.1.

> Navegação: [Índice](README.md) · [Decisões finais](DECISOES-GRILL-PRE-IMPLEMENTACAO.md) · [Paridade Rust (histórico)](history/RUST-CLI.md) · [Pesquisa](INSIGHTS-MINI-SWE-AGENT-GROK-BUILD.md) · [Viabilidade](VALIDACAO-VIABILIDADE-RATATUI-GROK-BUILD.md)  
>
> Status: **design funcional e visual aprovado; grill fechado em 2026-08-20**  
> Data: 2026-08-20  
> Escopo: fullscreen Windows da v1; inline e Unix não planejados  
> Plataforma: Windows-only  
> Superfícies: fullscreen; headless usa o mesmo runtime  
> Completude: **contrato TUI/runtime v1 descrito; fatia vertical integrada;
> gates M0–M3 ainda não concluídos**  
> Base técnica: Ratatui + Crossterm com modelo, caches e renderização controlados pelo Slim  
> Viabilidade: [VALIDACAO-VIABILIDADE-RATATUI-GROK-BUILD.md](VALIDACAO-VIABILIDADE-RATATUI-GROK-BUILD.md)

## 1. Objetivo deste documento

Este documento especifica o `slim-tui` sem depender do contexto da conversa que
o originou. Um agente de implementação deve conseguir:

1. entender o produto e seus limites;
2. criar os tipos e boundaries corretos;
3. implementar um milestone por vez;
4. saber exatamente o que testar;
5. reconhecer quando uma entrega está completa;
6. evitar decisões arquiteturais já rejeitadas.

O documento descreve o destino completo, mas **não autoriza uma implementação
big-bang**. A ordem dos milestones é normativa.

### 1.1 Histórico e contrato visual vigente

O log histórico de checkpoints foi movido para [DESIGN-SLIM-TUI-changelog.md](history/DESIGN-SLIM-TUI-changelog.md).

Decisões vigentes da revisão Slim 2.0 (2026-12-19):

- Modo único autônomo (`Auto`): sem `/mode`, `Shift+Tab` ou prefixo `Auto · ` no rodapé.
- Palco centralizado com medida máxima de 96 colunas quando não há Inspector acoplado.
- Transcrição ancorada no topo abaixo da `SessionRail`, sem linha horizontal cheia em `● Slim`.
- Welcome compacto (3 a 4 linhas), sem logo ASCII duplicado nem animação sheen; `/login` sempre visível quando desconectado.
- Contraste: `user_prompt_bg` `#1B1D22`, `code_bg` `#121316`, `code_label` em `muted` itálico, `tail` em `muted`, corpo de erro em `text` com trilho `error`.
- Composer com altura proporcional (`min(content + 2, max(3, height / 3))`), movimento vertical `↑`/`↓` em rascunho multilinha e `!` âmbar em modo shell.
- Rodapé sem `Auto` e sem `Shift+Tab`, com destaque de alerta âmbar em `N novas`.
- Overlays unificados sob `Ctrl+C` seguro, `Esc` em Z-order estrito e `Paste` nos filtros.
- Pickers (`/model`, `/resume`, `/rewind`, `/effort` e paleta `Ctrl+P`) e painéis (`/login`, `/jobs`, `/mcp` e popup `@mention`) ancorados na base no estilo Pi: alinhados ao palco central de 96 colunas (`band`, margem de 1 célula) sobre `background`, mantendo a transcrição visível acima, com apenas duas linhas horizontais (`─` no topo e na base), espaçadores de respiro, prompt `> `, seta `→ `, marca `✓ ` para o item ativo, altura ajustada ao conteúdo e sem caixas flutuantes nem faixas cinzas. Apenas a confirmação destrutiva `job_exit_confirm` aplica `backdrop`.

## 2. Decisões fechadas

Estas decisões não devem ser reabertas durante a implementação sem uma revisão
explícita deste design:

| Tema | Decisão |
|---|---|
| Framework | Ratatui sobre Crossterm |
| Estratégia | híbrida: infraestrutura externa, modelo/render pipeline próprios |
| Estado | reducer único e effects assíncronos |
| Render | puro; sem I/O nem mutação de estado de aplicação |
| Superfície inicial | fullscreen em alternate screen |
| Segunda superfície | headless, reutilizando o mesmo AppHandle/ViewModel |
| Layout | conversa focada; SessionRail adaptativa substitui a antiga ContextRail fixa; Todo fixo; composer elevado; inspectors adaptativos |
| Tema default | near-black estratificado, verde Slim + azul estrutural, profundidade sem card soup |
| Mensagens | alinhadas à esquerda e fluidas; prompt do usuário pode usar surface elevada |
| Densidade | transcript compacto; composer boxed com três rows normais; rails operacionais com uma row |
| Tools | sucessos agrupados por nome/turno; running/falha/cancelamento em rows próprias |
| Code/diff | code em rail neutra; diff com highlight de linha e intraline |
| Plataforma | Windows-only |
| Unix/inline | não planejados |
| Histórico visual | blocos tipados com IDs e revisions estáveis |
| Streaming | primeiro delta imediato; demais coalescidos em até 16 ms |
| Motion | clock monotônico a 20 fps nominais (50 ms) somente quando run/stream visível anima; welcome é estática e não agenda ticks; shimmer cossenoidal no rótulo vivo, pulso suave em spinner/rail/caret, faísca de foco e entrada de hairline em sheets; reduced motion zera ticks de animação e congela glyph/caret, preservando apenas StatusTick semântico de 1 Hz enquanto a ActivityRail visível envelhece o elapsed |
| Event delivery | lifecycle lossless; deltas/ticks/resize coalescíveis |
| Caches | parse, wrap e layout separados por dependência |
| Extensões | custom blocks versionados somente após o core estabilizar |
| Crates | `slim-tui` com AppHandle tipado; core fica em `slim-core` |

## 3. O que será construído

### 3.1 Capacidades finais

As capacidades abaixo descrevem o renderer fullscreen da v1. Qualquer menção
posterior a `InlineBackend`, Unix ou parity entre surfaces é referência histórica
e não autorização de implementação.

- chat interativo com streaming;
- scrollback virtualizado;
- composer multiline em box de três rows, com uma row editável e fallback compacto;
- render de Markdown e código;
- blocos de user, assistant, thinking, tool, system, compaction e error;
- tools com progress, output expandível e cancelamento;
- operational bar adaptativa abaixo do composer;
- Todo em dock fixo acima do composer;
- drawers para diff, activity, session tree e diagnóstico;
- overlays/modals empilháveis;
- busca no histórico visível;
- themes semânticos;
- mouse opcional;
- clipboard e bracketed paste;
- reduced motion e fallback de glyphs;
- imagens quando o terminal oferecer protocolo suportado;
- fullscreen Windows;
- custom blocks/widgets somente se necessários ao core, sem plugin system;
- golden tests, PTY E2E, fault injection e benchmarks long-session.

### 3.2 Fora do escopo do `slim-tui`

O crate não implementa:

- provider de LLM;
- agent loop;
- tool execution;
- permissions/sandbox, ausentes do produto Slim por decisão normativa;
- compaction;
- persistência de sessão;
- filesystem/VCS;
- MCP;
- subagentes.

Skills, MCP e subagentes são requisitos do runtime da v1. Estão fora do
`slim-tui` apenas por ownership: chegam como `UiEvent`/ViewModel e aparecem no
transcript, status e activity views; a interface não executa skill, MCP call ou
child agent.

Esses subsistemas publicam eventos e recebem comandos por interfaces tipadas.
A TUI apresenta e coleta interação por um `AppHandle` tipado; ela não se torna a
autoridade de domínio nem executa providers/tools diretamente.

## 4. Princípios de arquitetura

### 4.1 Fluxo unidirecional

```text
TerminalEvent ─┐
AgentEvent ────┤
Tick ──────────┼─> Action ─> reduce(AppState, Action) ─> Effect[]
AsyncResult ───┘                    │                        │
                                    ▼                        ▼
                                ViewModel              EffectRunner
                                    │                        │
                                    ▼                        └─> Action
                               LayoutPlan
                                    │
                                    ▼
                                  Frame
                                    │
                                  │
                                  ▼
                          FullscreenBackend
```

### 4.2 Uma autoridade de estado

`AppState` é a única autoridade do estado visual e interativo. Componentes não
guardam cópias divergentes de session, focus, scroll ou tool status.

Caches podem ter mutabilidade interna, mas:

- derivam somente de dados versionados;
- podem ser descartados a qualquer momento;
- nunca são persistidos como estado de produto;
- um cache miss não muda a semântica do frame.

### 4.3 Render puro

Render recebe `&ViewModel`, `LayoutPlan`, theme e um buffer. Ele não pode:

- executar I/O;
- enviar commands;
- alterar `AppState`;
- aguardar futures;
- chamar relógio global diretamente;
- ler filesystem;
- iniciar timers.

Animações recebem um `FrameClock` já calculado pelo loop.

### 4.4 Effects explícitos

Toda ação externa é um `Effect`, por exemplo:

- enviar prompt;
- abortar run;
- cancelar tool;
- copiar texto;
- abrir link;
- carregar imagem;
- mudar backend;
- salvar setting;
- solicitar snapshot de sessão.

O effect runner executa o trabalho e publica `Action::EffectCompleted` ou
`Action::EffectFailed`.

## 5. Dependências técnicas

O snapshot do Grok Build estudado usa Ratatui 0.29 e Crossterm 0.28. Esses
números são referência de arquitetura, não obrigação de versão. O plano de
implementação deve fixar versões compatíveis atuais e registrar o lockfile.

### 5.1 Runtime

| Capacidade | Dependência pretendida |
|---|---|
| terminal buffer/layout/diff | `ratatui` |
| eventos, raw mode, alternate screen | `crossterm` |
| async/event loop | runtime async do Slim |
| cancelamento | token de cancelamento do runtime |
| Unicode width | `unicode-width` |
| grapheme boundaries | `unicode-segmentation` |
| Markdown | `pulldown-cmark` |
| syntax highlight | `syntect`, inicializado sob demanda |
| motion/transições complexas | `tachyonfx`, opcional e somente após spike |
| imagens capability-gated | `ratatui-image`, somente em M3 |
| session tree | `tui-tree-widget` somente se reduzir código sem criar estado paralelo |
| serialização de themes/API | `serde` |

### 5.2 Desenvolvimento

| Capacidade | Ferramenta pretendida |
|---|---|
| snapshots de buffers | `insta` ou equivalente |
| property tests | `proptest` ou equivalente |
| PTY | `portable-pty`; adapter ConPTY nativo somente se um teste demonstrar capability ausente |
| benchmarks | Criterion ou harness do workspace |
| fault injection | adapters fake do `slim-tui-testkit` |

### 5.3 Regra de dependência

Nenhuma dependência entra apenas porque o Grok Build a utiliza. Para cada crate:

1. identificar o boundary que ela resolve;
2. confirmar suporte Windows;
3. verificar impacto no binário e startup;
4. adicionar teste do comportamento esperado;
5. registrar licença.

### 5.4 Estratégia de componentes estilo termcn

Não existe equivalente direto do `termcn` para Rust/Ratatui no conjunto
avaliado. O `termcn` publica componentes React para Ink/OpenTUI; não oferece
crate Rust, widgets Ratatui ou adapter oficial. Portanto:

- não consumir registry `termcn` no build do Slim;
- não adicionar Bun, Node, React, OpenTUI ou Zig ao runtime/release;
- não usar sidecar JS nem segundo proprietário de stdin/raw mode/alternate screen;
- não migrar para `iocraft`, `tui-realm` ou outro framework apenas para obter
  componentes visuais;
- portar comportamento e linguagem visual para código Rust source-owned;
- preservar notices/licença MIT quando houver cópia substancial e registrar
  commit, arquivo estudado e proveniência.

#### Stack recomendada

| Necessidade | Decisão |
|---|---|
| layout, surfaces, borders, gauges, scrollbar | widgets/primitives nativos do Ratatui |
| spinner, streaming caret, progress conhecido | `FrameClock` + widget interno; sem crate de spinner |
| fades, dissolve, drawer e highlight temporário | considerar `tachyonfx` após benchmark |
| Markdown | `pulldown-cmark` com sanitização própria |
| syntax highlight | `syntect` lazy e bounded |
| imagens | `ratatui-image` somente no milestone capability-gated |
| tree | avaliar `tui-tree-widget`; rejeitar se duplicar focus/selection state |
| composer | implementação Slim; não adotar textarea genérico que perca paste atômico |

`tachyonfx` não é requisito para spinner, caret ou progress rail. Esses efeitos
são pequenos e determinísticos com `FrameClock`. A dependência só entra se
transições compostas demonstrarem ganho visual e mantiverem os budgets.

#### Kit interno source-owned

O Slim mantém um kit pequeno, equivalente à filosofia shadcn/termcn: código
copiado/portado pertence ao repositório e segue o theme/reducer local.

```text
Surface
Rail
ModalFrame
ComposerFrame
StateGlyph
ProgressTrack
StreamingText
ThinkingBlock
ToolBlock
CommandPalette
Scrollbar
```

Contrato de cada componente:

```text
ViewModel + Rect + Theme + FrameClock → Buffer
```

Componente não pode executar I/O, iniciar timer, consumir channel, consultar
relógio global, alterar `AppState` ou manter autoridade paralela. Interação gera
`Action`; estado volta pelo reducer.

#### Ordem de port

1. `ThinkingBlock` + `ProgressTrack`/spinner;
2. `StreamingText` + caret reduced-motion-safe;
3. `CommandPalette`;
4. lifecycle visual de tools;
5. componentes adicionais somente quando usados por fluxo real.

Primeiro spike usa somente Ratatui. `tachyonfx` entra numa segunda comparação,
contra a versão nativa, para fade de overlay, focus transition, dissolve,
drawer e highlight temporário.

Gate do spike:

- buffers reais em 40×8, 80×24 e 140×40;
- truecolor, ANSI16 e no-color;
- motion normal e reduced motion sem mudança de layout;
- Unicode/CJK/emoji/combining;
- input→frame p95 dentro de 16 ms;
- resize/shutdown/restore Windows sem segundo event loop;
- ganho visual claro contra implementação Ratatui simples.

## 6. Estrutura lógica do crate

O crate inicial permanece único, com módulos internos:

```text
slim-tui
├── api             tipos públicos e UiCommand/UiEvent
├── app             AppState, Action, reducer e ViewModel
├── runtime         event loop, scheduling, channels e EffectRunner
├── surface         trait + fullscreen
├── terminal        RAII guard, capabilities e platform adapters
├── block           modelo de blocos e renderers
├── component       primitives source-owned inspiradas em termcn
├── render          pipeline, buffers, caches e virtualização
├── layout          breakpoints, LayoutPlan e hit testing
├── composer        editor, history, paste e completion
├── todo_dock       projeção residente e expansão in-place do Todo
├── overlay         stack, focus e modal lifecycle
├── inspector       diff, activity, tree e diagnostics
├── input           keymap, mouse e normalization
├── theme           tokens, glyphs e capabilities
├── markdown        parse e highlight
├── image           protocols e fallback
├── telemetry       métricas sem conteúdo
└── testkit         clocks, backends, fixtures e PTY helpers
```

Não criar um crate separado para cada módulo. A extração exige um consumidor
independente ou redução comprovada de compile time/coupling.

## 7. API entre harness e TUI

### 7.1 Identificadores

Usar newtypes, nunca strings intercambiáveis:

```rust
pub struct SessionId(pub Arc<str>);
pub struct MessageId(pub Arc<str>);
pub struct BlockId(pub Arc<str>);
pub struct ToolCallId(pub Arc<str>);
pub struct ToolBatchId(pub Arc<str>);
pub struct ContentHandle(pub Arc<str>);
pub struct ContentRequestId(pub u64);
pub struct PageCursor(pub u64);
pub struct InteractionRequestId(pub Arc<str>);
pub struct OverlayId(pub u64);
pub struct EffectId(pub u64);
pub struct PromptId(pub u64);
pub struct PromptGeneration(pub u64);
pub enum PromptOrigin { Direct, Queued }
pub struct PromptAdmission {
    pub id: PromptId,
    pub generation: PromptGeneration,
    pub origin: PromptOrigin,
}
```

### 7.2 Eventos recebidos

```rust
pub enum UiEvent {
    SessionSnapshot(SessionSnapshot),
    SessionChanged(SessionMeta),
    RunStarted { run_id: RunId },
    RunEnded { run_id: RunId, outcome: RunOutcome },
    UserMessageAdded(UserMessageView),
    AssistantStarted(AssistantStart),
    AssistantDelta(AssistantDelta),
    AssistantEnded(AssistantEnd),
    ThinkingStarted(ThinkingStart),
    ThinkingDelta(ThinkingDelta),
    ThinkingEnded(ThinkingEnd),
    ToolStarted(ToolStart),
    ToolOutput(ToolOutput),     // output final do executor; preview ≤ 512 + `…`
    ToolProgress(ToolProgress), // snapshot intermediário; preview ≤ 512 + `…`
    ToolEnded(ToolEnd),
    CompactionStarted(CompactionView),
    CompactionEnded(CompactionView),
    ModeChanged(ModeView),
    CapabilitySurfaceChanged(CapabilitySurface),
    PlanChanged(PlanView),
    TodoChanged(TodoView),
    GoalChanged(GoalView),
    ActivityChanged(ActivityView),
    UsagePartial { input_tokens: u64, output_tokens: u64 },
    Usage { input_tokens: u64, output_tokens: u64 }, // terminal/final da request
    UsageEstimate { request_id: u64, context_tokens: u64, context_window_tokens: u64 },
    UsageEstimateForRun { run_id: u64, request_id: u64, context_tokens: u64, context_window_tokens: u64 },
    ApprovalRequired {
        request_id: InteractionRequestId,
        summary: Arc<str>,
        persisted: bool,
    },
    InputRequired {
        request_id: InteractionRequestId,
        prompt: Arc<str>,
        options: Arc<[Arc<str>]>,
        persisted: bool,
    },
    InteractionAcknowledged {
        request_id: InteractionRequestId,
        accepted: bool,
        message: Arc<str>,
    },
    StatusChanged(StatusSnapshot),
    QueueChanged(PromptQueueSnapshot),
    ContentPageLoaded(ContentPageView),
    Notification(NotificationView),
    FatalError(FatalUiError),
}
```

Os eventos de preparação (`PromptPreparationCancelled`,
`PromptPreparationFailed` e `PromptPreparationHandled`) carregam o
`PromptAdmission` admitido pelo reducer. O início e os terminais de uma run
preparada também carregam essa admissão e o `run_id`; um terminal só pode
resolver a preparação/run que corresponda a ambos. Eventos duplicados ou
tardios não resolvem uma admissão posterior, mesmo quando o texto do prompt é
igual.

Regras:

- cada stream possui sequence monotônica;
- `Ended` carrega o snapshot final integral da entidade;
- delta pode ser coalescido;
- snapshot recupera qualquer gap;
- eventos não carregam secrets não redigidos;
- o lifecycle executor de tool preserva `ToolBatchId + ToolCallId`, argumento
  resumido já redigido, duração em milissegundos e `ContentHandle`; nome de tool
  nunca é chave de correlação;
- campos desconhecidos em protocolos externos falham soft quando seguro.
- reasoning possui fronteira causal canônica
  `ThinkingStarted → ThinkingDelta* → ThinkingEnded`. Protocolos sem eventos
  nativos de abertura/fechamento inferem a abertura no primeiro reasoning e o
  fechamento, uma única vez, antes do primeiro texto, tool call ou stop;
- `Responding` começa somente no primeiro `AssistantDelta`. Request em voo sem
  conteúdo recebido não é apresentado como resposta ativa;
- após `ToolEnded`, enquanto não chegou novo reasoning ou texto, a fase é
  `AwaitingProvider`. Essa espera termina apenas por evento causal posterior ou
  por um outcome terminal da run.
- input/approval só é projetado quando possui `InteractionRequestId` não vazio,
  bounded e ligado a uma rota de resposta. Eventos legados sem ID não criam
  bloco nem estado `WaitingForInput`;
- `persisted` informa se o pending pode ser reconstruído após reopen. O reducer
  mantém o request pendente durante outcome terminal e replay até receber um
  acknowledgement correlacionado;
- request duplicado com mesmo ID e payload é idempotente; payload conflitante
  não substitui o original e solicita resync. Ack desconhecido, stale ou
  duplicado não muta outro request.
- o bridge aplica namespace de `run_id` tanto ao request quanto ao ack antes
  de expor a identidade à TUI; reuso do ID bruto pelo provider em runs
  diferentes nunca cruza autorização nem lifecycle.

Eventos e comandos das revisões de 2026-09-28 (fora do bloco acima por serem
aditivos): `UiEvent::{WorkspaceFiles, UserShellFinished, SessionTitleChanged,
SessionsListed, TurnsListed}` e `UiCommand::{RequestWorkspaceFiles,
RunUserShell, RenameSession, ListSessions, ResumeSession, ListTurns,
RewindSession}`. Toda requisição de lista carrega `request_id` e a TUI descarta
respostas de outro id; o host responde sempre, com `error` quando não pôde
listar, para que nenhum overlay espere indefinidamente. `UserShellFinished`
viaja na lane de dados, atrás do `ToolEnded` do mesmo comando, para não
ultrapassá-lo; `WorkspaceFiles` e as listas usam a lane de controle. O lado
host trata os comandos em todos os pontos de despacho (ocioso, preparando,
login, run ativa, entrega pendente).

### 7.3 Comandos emitidos

```rust
pub enum UiCommand {
    SendPrompt(PromptDraft),
    PreparePrompt { prompt: PromptDraft, admission: PromptAdmission },
    CancelPromptPreparation { admission: PromptAdmission },
    EnqueuePrompt(PromptDraft),
    Steer(PromptDraft),
    AbortRun { run_id: RunId },
    CancelTool { tool_call_id: ToolCallId },
    RetryLastTurn,
    SelectModel(ModelSelection),
    SetMode(OperatingMode),
    AnswerInput { request_id: InteractionRequestId, answer: Arc<str> },
    Approve { request_id: InteractionRequestId },
    Reject { request_id: InteractionRequestId },
    SpawnSubagent(SubagentSpawnRequest),
    CancelSubagent { child_id: ChildId },
    ExecuteSlashCommand(SlashInvocation),
    RequestSessionSnapshot,
    NavigateSessionTree { entry_id: EntryId },
    SetTodoState(TodoMutation),
    ChangeSetting(SettingMutation),
    RequestContentPage {
        handle: ContentHandle,
        request_id: ContentRequestId,
        cursor: Option<PageCursor>,
    },
    Shutdown,
}
```

O harness pode rejeitar qualquer comando. Resposta enviada marca somente
`response_pending`; não conclui o bloco localmente. Apenas
`InteractionAcknowledged` com o mesmo request ID conclui (`accepted=true`) ou
falha (`accepted=false`) e limpa o pending. Host sem handler emite ack rejeitado
visível (`interaction route unavailable`); a TUI nunca simula sucesso local.
`SendPrompt` continua aceito por chamadores programáticos antigos; o reducer usa
`PreparePrompt` para correlacionar admissão, cancelamento e terminais.

### 7.4 Contrato de interação da v1

- `CapabilitySurface` carrega o modo atual e o conjunto visível de capabilities:
  `Auto` pode expor tools irrestritas; `Plan`/`Read-only` expõem read/list/search,
  resources e prompts, mas não shell, writes, scripts ou MCP tools.
- `ActivityView` identifica `tool`, `mcp` ou `child`, com id, estado, duração,
  preview, cancelabilidade e expansão.
- `PlanView` carrega versão, passos, dependências, status e `approval_required`.
- `GoalView` carrega estado, budget restante, causa de bloqueio e assurance.
- `InputRequestView` carrega id, pergunta, opções e estado de persistência.

- A sessão começa em `Auto`.
- `Shift+Tab` percorre `Auto → Read-only → Plan → Code → Auto`; `/mode` é o
  caminho textual equivalente (`/mode auto|read-only|plan|code`).
- `Plan` e `Read-only` exibem o catálogo de capabilities recebido em
  `CapabilitySurfaceChanged`; a TUI não calcula permissões.
- Aprovar/rejeitar emite `Approve`/`Reject`; somente o acknowledgement do
  harness confirma o resultado. A transição de Mode continua dependente de
  `ModeChanged`.
- `InputRequired` abre um bloco com pergunta/opções; o composer envia
  `AnswerInput`. Em headless, o mesmo pending permanece persistido e
  correlacionado pelo request ID.
- se existirem vários requests pendentes, a interação captura o mais recente;
  requests anteriores permanecem visíveis e correlacionáveis.
- `ActivityChanged` cobre tool, MCP e subagente. `/jobs` inspeciona processos
  da sessão conforme §15.7.1; atividade transitória mantém seu papel no turno.
- reasoning aparece como `ThinkingBlock` recolhido por padrão; expandir é uma
  ação visual e não altera o contexto enviado ao provider.
- mensagens aguardando execução viram `QueuedUserBlock` no transcript, em ordem
  FIFO, com estado `queued` até serem consumidas; trechos consecutivos têm
  apresentação recolhível, sem mover blocos através de saídas do agente
  (implementado em G244, 2026-08-25: Enter/Alt+Enter durante run enfileira;
  a fronteira de turno drena um prompt por vez via `PreparePrompt` com
  `PromptOrigin::Queued`).

Em sessões persistidas, a fila usa um journal separado por sessão em
`.slim/queues/`, com o mesmo lock, sincronização e limite de tamanho do JSONL
durável. A retirada para execução é gravada como `in_flight` antes de enviar
o comando; só um término aceito libera essa referência. Ao restaurar, a fila
fica pausada. Uma execução sem confirmação volta ao início da fila com aviso
para conferir efeitos antes de repetir; não há reexecução automática. Falha
de persistência interrompe a entrega do comando. Sem identidade de sessão
persistida, a fila continua apenas em memória.

Jobs shell no loop Auto devolvem o controle após `yield_ms` (1 s por padrão).
O resultado inicial com `job_id`/`running` indica lançamento; a conclusão do
processo é enviada depois ao modelo e registrada em `ToolProcessFinished`.
Na mesma execução, a saída final `ToolJobOutput` e o único `ToolFinished`
atualizam o bloco da chamada. Entre execuções, `/jobs` mostra o estado terminal
e a saída; a nota de conclusão mantém o ID sem associar fatos a chamadas novas.
O agente usa `shell_job` para list/status/output/wait/interrupt/cancel, sem polling.
Na TUI o fim da resposta libera o composer; conclusões ociosas entram como
notas do harness no próximo prompt. Headless mantém espera ao final. Esc
cancela jobs iniciados pelo run cancelado; a sessão encerra todos ao sair/trocar. Limites e detalhes: [contrato do shell](reference/CLI-AND-RUNTIME.md).

### 7.4.1 Seleção de Astra e velocidade Codex

`/models` inclui GPT-6 Astra. O seletor interativo apresenta os níveis de
reasoning disponíveis na própria lista; `←/→` ajustam o esforço do item em
foco. Tab alterna Normal/Fast sem aplicar somente nos modelos Codex. Enter
envia modelo, esforço e velocidade juntos; Esc descarta a escolha pendente.
O backend confirma a projeção com
`ModelChanged`, `EffortChanged` e `CodexSpeedChanged`; falha de autenticação
mantém a seleção anterior. Persistência usa `model`, `effort` e `codex_fast`.
Fast solicita prioridade de processamento com maior uso; não reduz reasoning
e não habilita novas ferramentas. Disponibilidade continua sujeita à conta Codex.

O controle de esforço também aparece para modelos de catálogo (OpenCode Go,
Zen, ClinePass ou Command Code) que declarem níveis. O painel mantém o esforço
ativo quando suportado e mostra apenas os níveis do registro. Velocidade e Tab
ficam restritos a Codex. Modelo sem níveis declarados aplica diretamente com
Enter. Esc fecha o painel sem aplicar alterações. O comando textual
`/model <id>` mantém a etapa de esforço para ClinePass, Command Code e xAI
quando há níveis conhecidos; em Go/Zen mantém o esforço da sessão quando
suportado, senão o primeiro nível.

ClinePass e Command Code usam `gateway_reasoning_levels` tanto no fallback
quanto no catálogo atualizado: DeepSeek V4.1 Flash oferece low/high/max;
V4 Pro/Flash oferece high/max. No Command Code, Claude segue a lista por
versão, e Grok reutiliza o registro xAI. A ausência de níveis confirmados não
significa ausência de reasoning: esses IDs mantêm a seleção direta, sem
inventar opções. O worker valida o nível conhecido antes de aplicar à sessão e o
adapter conserva o valor no campo do protocolo correspondente.

Fontes consultadas em 2026-09-21: [Command Code](https://commandcode.ai/docs/settings),
[Cline](https://docs.cline.bot/api/chat-completions),
[DeepSeek](https://api-docs.deepseek.com/guides/thinking_mode/),
[Claude](https://platform.claude.com/docs/en/build-with-claude/effort) e
[xAI](https://docs.x.ai/developers/model-capabilities/text/reasoning).
A aceitação dos níveis pelo gateway ainda depende de validação autenticada;
os testes locais verificam seleção e serialização do request.

### 7.5 Provider OpenCode Go

`ProviderKind::OpenCodeGo` é identidade lógica própria. O modelo selecionado
resolve um protocolo de wire documentado — Chat Completions, Responses ou
Messages — sem probing faturável e sem depender de arquivos do Pi. O modelo
padrão é `deepseek-v4-flash`; a base oficial é
`https://opencode.ai/zen/go/v1`.

O registro embutido contém somente os 25 modelos presentes na tabela oficial
OpenCode Go, mais `muse-spark-1.3-contributor` (adicionado em 2026-09-03) e
`deepseek-flash` (DeepSeek V4.1 Flash, adicionado em 2026-09-10; o id digitado
`deepseek-v4.1-flash` é aceito e normalizado para o id roteável do gateway,
distinto do `deepseek-v4-flash` 4.0). IDs retornados por `/v1/models` sem
protocolo documentado não ficam selecionáveis. Context window, output cap,
imagem e reasoning só são anunciados quando há metadata conhecida; campo
incerto permanece desconhecido e nunca vira valor exato inventado.

Muse Spark 1.2 e 1.3 Contributor usam Responses (`/responses`), conforme a
[tabela oficial de endpoints](https://opencode.ai/docs/go/#endpoints) conferida
em 2026-09-06. Atualizar disponibilidade não altera o protocolo embutido.
O seletor oferece low, medium, high e xhigh, enviados em `reasoning.effort`;
o Slim não anuncia max para esses modelos no Go. Esses níveis chegam ao
usuário pelo passo de esforço do §7.4.1, e não pelo esforço global persistido.

`/models` materializa cache/fallback imediatamente e atualiza disponibilidade
em background pelo catálogo público bounded. Refresh válido intersecta IDs com
o registro; falha preserva cache/fallback. O catálogo não valida chave e não
carrega segredo. Credenciais obedecem `SLIM_API_KEY` → `OPENCODE_API_KEY` →
`auth.json`; a TUI coleta API key mascarada em `SensitiveText`, persiste pelo
writer atômico existente e nunca envia o segredo por transcript/notification.

### 7.6 Provider Command Code

`ProviderKind::CommandCode` é identidade lógica própria. A base oficial é
`https://api.commandcode.ai/provider/v1`. O modelo padrão é
`deepseek/deepseek-v4.1-flash`. Chat Completions em `/chat/completions`; modelos
cujo id começa com `claude` ou contém `/claude` usam Anthropic Messages em
`/messages`. Credenciais: `SLIM_API_KEY` → `COMMANDCODE_API_KEY` → `CMD_API_KEY`
→ `auth.json` (`command-code`).

`GET /models` é público e é a fonte da verdade: qualquer id com charset válido
fica selecionável, inclusive modelos ausentes do bundle. O bundle (~12 modelos)
só entra como fallback offline. Cache em `%USERPROFILE%\.slim\command-code-models.json`
(override `SLIM_COMMANDCODE_MODELS_FILE`). Aliases CLI: `command-code`,
`commandcode`, `cmd`.

### 7.7 Provider ClinePass

`ProviderKind::ClinePass` fala Chat Completions em
`https://api.cline.bot/api/v1/chat/completions`. O modelo padrão é
`cline-pass/qwen3.7-max`. Somente slugs `cline-pass/…` com charset válido são
aceitos — o catálogo ao vivo (`GET https://api.cline.bot/api/v1/models`, Bearer)
fornece os modelos desse namespace; o bundle estático é fallback quando o GET
falha ou não contém modelos elegíveis. Esse endpoint também lista o catálogo
geral Cline, que não equivale à assinatura ClinePass. O limite de 256 modelos
aplica-se ao subconjunto elegível, preservando o limite bruto de 1 MiB.
Credenciais: `SLIM_API_KEY` → `CLINEPASS_API_KEY` → `auth.json`.
Aliases CLI: `clinepass`, `cline-pass`, `cp`.

### 7.8 Provider Open Design

`ProviderKind::OpenDesign` fala Chat Completions em
`https://amr-link.open-design.ai/v1/chat/completions`. O modelo padrão é
`deepseek-v4.1-flash`. `GET /v1/models` exige Bearer e é a fonte da verdade:
modelos `enabled: false` são ignorados, `context_budget` (senão
`context_limit`) vira janela de contexto e `output_budget` o teto de saída;
imagens vêm de `input_modalities`. O bundle estático é fallback offline. Cache
em `%USERPROFILE%\.slim\open-design-models.json` (override
`SLIM_OPEN_DESIGN_MODELS_FILE`); com `--endpoint`/`SLIM_ENDPOINT` customizado a
chave nunca é enviada ao catálogo. Na TUI o grupo **Open Design** é o 5 do
`/models`; `/login open-design` abre o campo mascarado.
Credenciais: `SLIM_API_KEY` → `OPEN_DESIGN_API_KEY` → `auth.json` (`open-design`).
Aliases CLI: `open-design`, `opendesign`, `od`.

### 7.9 Provider Devin

`ProviderKind::Devin` fala o protocolo Connect sobre protobuf no backend
Cascade (`https://server.codeium.com`), o mesmo fio do `devin` do oh-my-pi:
unary `GetUserJwt`/`AssignModel` em `application/proto` e stream
`GetChatMessage` em `application/connect+proto` (1 byte flag + u32be). A
credencial viaja em `Metadata.api_key`, nunca em header — `prepare` registra
`Bearer` sintético só para credential-scope e `connect_preflight` o remove
antes do POST. `AssignModel` roda só para modelos com `model_router` (o alias
`adaptive`), resolvendo `chat_model_uid` e `assignment_jwt` para o request.
O modelo padrão é `swe-1-6`; o bundle estático é seed offline e
`GetCliModelConfigs` refresca o catálogo, colapsando famílias por esforço. Na
TUI o grupo **Devin** é o 6 do `/models`; `/login` abre o login da conta no
navegador (`oauth/devin.rs`) e guarda o token de sessão no slot `devin`.
Credenciais: `SLIM_API_KEY` → `DEVIN_API_KEY` → `auth.json` (`devin`).
Aliases CLI: `devin`, `devin-agent`, `swe`.

## 8. Estado da aplicação

### 8.1 AppState

```rust
pub struct AppState {
    pub session: SessionView,
    pub scrollback: ScrollbackState,
    pub composer: ComposerState,
    pub todo_dock: TodoDockState,
    pub overlays: OverlayStack,
    pub inspector: InspectorState,
    pub focus: FocusState,
    pub viewport: ViewportState,
    pub surface: SurfaceState,
    pub capabilities: SurfaceCapabilities,
    pub theme: ThemeState,
    pub notifications: NotificationState,
    pub keymap: Keymap,
    pub pending_effects: HashMap<EffectId, PendingEffect>,
    pub clock: FrameClock,
    pub activity: Option<ActivityState>,
    pub revisions: RevisionSet,
}
```

### 8.2 SessionView

Contém somente dados necessários à apresentação:

- session id e display name;
- cwd display-safe;
- modelo/provider/profile/effort;
- Mode e capability surface; não existe Permission state;
- context usage estimado/exato, window configurada, totais billable e cost;
- run state;
- prompt queue;
- Todo/Plan/Goal summary, incluindo version, budget e assurance;
- activity summary;
- diagnostics counters.

O transcript visual vive em `ScrollbackState`, não duplicado em `SessionView`.

### 8.3 RevisionSet

Revisions determinam invalidação:

```rust
pub struct RevisionSet {
    pub content: u64,
    pub fold: u64,
    pub theme: u64,
    pub viewport: u64,
    pub focus: u64,
    pub status: u64,
}
```

Não usar timestamps como revision. Uma mutação que não muda visualmente não
incrementa a revision correspondente.

## 9. Actions, reducer e effects

### 9.1 Action

```rust
pub enum Action {
    UiEventReceived(UiEvent),
    Key(KeyEvent),
    Paste(PasteEvent),
    Mouse(MouseEvent),
    Resize { width: u16, height: u16 },
    Tick(FrameClock),
    OpenOverlay(OverlaySpec),
    CloseTopOverlay,
    ToggleInspector(InspectorKind),
    ToggleTodoDock,
    ToggleBlock(BlockId),
    Scroll(ScrollIntent),
    Composer(ComposerAction),
    SubmitComposer(SubmitMode),
    EffectCompleted { id: EffectId, output: EffectOutput },
    EffectFailed { id: EffectId, error: EffectError },
    SurfaceLost(SurfaceError),
    RequestShutdown(ShutdownReason),
}
```

`ToggleBlock(BlockId)` valida o ID no reducer e alterna somente blocos com
display recolhível. A mutação incrementa `revisions.fold`, preserva o mesmo
`BlockId` e normaliza para zero o `row_offset` da âncora daquele bloco quando
o novo estado reduz sua altura.

### 9.2 Reducer

Assinatura conceitual:

```rust
fn reduce(state: &mut AppState, action: Action) -> Vec<Effect>;
```

Invariantes:

- reducer nunca bloqueia;
- reducer nunca chama async;
- reducer nunca escreve terminal;
- reducer não ignora erro silenciosamente;
- reducer valida IDs/revisions antes de aplicar delta;
- toda mudança visual incrementa revision apropriada;
- actions duplicadas são idempotentes quando o protocolo permitir.
- Enter instala uma única admissão síncrona na mesma redução que emite
  `PreparePrompt`; um novo envio durante a preparação entra na fila existente;
- Esc cancela a preparação OAuth identificada antes de abortar uma run ativa;
  resultados tardios não iniciam uma run cancelada.

### 9.3 Effect

```rust
pub enum Effect {
    Send(UiCommand),
    CopyToClipboard { text: Arc<str> },
    OpenUrl { url: Arc<str> },
    LoadImage { image_id: ImageId, source: ImageSource },
    PersistUiSetting(SettingMutation),
    RequestRender(RenderUrgency),
    ExitProcess(ExitIntent),
}
```

`RequestRender` é hint; o scheduler pode coalescer. `Send`, completion e errors
não podem ser descartados.

## 10. Event loop e scheduling

### 10.1 Canais

Usar um canal core→projector bounded de 1.024 eventos e, depois da projeção,
dois lanes bounded:

- **control lane imediata:** input, abort/cancel, resize, auth e estado global;
- **stream lane ordenada:** `RunStarted`, user echo, deltas de texto/reasoning,
  boundaries de thinking, lifecycle e progress de tool, accounting causal
  (`ContextSnapshot`/`Usage*`), activity/input, fatal causal, `AssistantEnded`
  e terminais de run.

A stream lane é bounded e lossless; somente deltas adjacentes compatíveis podem
ser coalescidos. Start, conteúdo e terminal do mesmo run compartilham a mesma
ordem causal, evitando que `RunStarted` ou completion ultrapassem seus próprios
deltas. O control lane continua drenado primeiro para cancelamento responsivo,
com tombstone até o próximo `RunStarted` ordenado. Fairness por iteração: no
máximo 32 control events e depois no máximo 1.024 stream events; se o budget
control esgotar, o batch seguinte continua control antes de tocar data, porque
a posição 33 ainda pode conter um terminal causal; um terminal consumido
exatamente na posição 32 também não libera seu sufixo até o próximo batch
drenar o prefixo data já enfileirado. Ao atingir o
budget, flushar o chunk, desenhar se dirty e devolver controle ao loop/input
antes do próximo batch; disconnect nunca pula flush/draw final. O projector usa backpressure interruptível por `CancellationToken`: durante execução, request inteira permanece lossless e ordenada na stream lane. Após cancel, deltas visuais de texto/reasoning e snapshots intermediários de tool progress podem ser abandonados; accounting causal, boundaries de tool, `AssistantEnded` e o protocolo de interação tipado (request/ack) migram para control e permanecem lossless. O consumer retém qualquer sufixo migrado sem drenar data até receber a identidade terminal (mesmo se o budget control quebrar o batch), depois drena apenas até o próximo `RunStarted` monotônico, aplica o causal antigo e só então ativa a próxima run; tombstone não bem-sucedido permanece imediato, enquanto `RunCompleted` expedido sempre é deferido até o fence data e fecha o fim do próprio sufixo para promover exatidão somente depois do accounting. ACK sem rota que chega durante `PendingRun` nunca ocupa o lugar do terminal: o terminal real é localizado por tipo e o ACK migra depois dele, preservando request→ack mesmo com a stream cheia. A task recebe cancelamento cooperativo e só sofre abort de segurança após timeout; assim usage e interação já observados não são perdidos, enquanto o desfecho verdadeiro segue no control lane para a stream cheia não ocultar o cancel.
`RunStarted` e todos os desfechos carregam `run_id` monotônico: um terminal que
ultrapassou a fila rejeita depois o start do mesmo ID, sem bloquear o próximo.
O tombstone preserva também o outcome real — Complete, Failed ou Cancelled —
para que assistant/tool tardios nunca sejam reclassificados como cancelados.
Boundaries de tool já iniciada não são deltas visuais descartáveis:
`ToolStarted/ToolEnded` permanecem lossless e migram para control após cancel;
`ToolProgress` é snapshot intermediário e pode ser descartado somente depois do
cancelamento para não transformar uma data lane cheia em deadlock.
Boundaries migradas entram no sufixo causal e só são reduzidas depois do
prefixo já enfileirado na data lane, evitando `ToolEnded` órfão.
Completion normal usa `try_send`; com stream exatamente cheia, `PendingRun`
continua atendendo Cancel/Shutdown em vez de bloquear o worker. Cada producer
sinaliza o wake event compartilhado após publicar e fecha sua cópia dos senders
antes do wake final de disconnect. Como `SetEvent` auto-reset coalesce sinais,
batch que esgota 32 control ou 1.024 data rearma o evento para o próximo batch.
O event loop espera atomicamente console input, wake das lanes ou deadline
visual, sem poll idle; outcome aceito para um `run_id` torna-se imutável.

Capacidades iniciais sugeridas:

- control: 256;
- data: 1.024;
- effects in-flight: 128.

Valores são configuráveis no testkit e viram métricas. Overflow do control lane
é fatal e visível. A data lane aplica backpressure e o coalescer devolve chunks
lossless ao atingir capacity; nenhum lifecycle/data event é descartado.

O canal core→projector usa `sync_channel(1_024)`. O sender faz `try_send` em
loop curto e consulta o mesmo `CancellationToken` da run: antes do cancel todo
evento aplica backpressure; depois do cancel texto/reasoning visual e
`ToolProgress` ainda não entregues podem ser abandonados. `ToolOutput` final,
accounting, boundaries de tool, `AssistantEnded` e interação continuam
lossless. O receiver permanece
ativo até o sender fechar. Se a fila estiver cheia no instante do cancel, um
evento causal pode substituir o payload visual mais antigo já retido; assim o
handoff permanece bounded, não bloqueia atrás de apresentação descartável e
não corta o sufixo causal.

### 10.2 Coalescing

| Evento | Regra |
|---|---|
| assistant text delta | concatenar apenas deltas adjacentes da stream corrente; `AssistantEnded` fecha a identidade |
| thinking delta | concatenar apenas deltas adjacentes entre `ThinkingStarted` e `ThinkingEnded` |
| tool progress | manter o snapshot mais recente somente para o mesmo `ToolBatchId + ToolCallId` |
| usage estimate | manter maior `context_tokens` somente para o mesmo `run_id` + `request_id` + window; run/request/window nova (inclusive window 0) substitui |
| resize | manter apenas dimensões mais recentes |
| tick | no máximo um pendente |
| mouse move/scroll | acumular delta dentro da frame window |
| lifecycle start/end | nunca coalescer |
| errors | nunca coalescer |

Antes de aplicar um `Ended`, flushar deltas pendentes da mesma entidade.
O coalescer pertence ao estado do event loop, não a uma chamada de drain:
persiste entre wakes, concatena thinking por stream, mantém somente o progress
mais recente da mesma `ToolCallId` e é descarregado por capacity, boundary,
disconnect ou deadline. Uma mudança de entidade nunca atravessa o flush causal.

### 10.3 Frame scheduling

- input local pede frame imediato;
- primeiro delta de cada stream de assistant/thinking e o primeiro progress de
  cada tool pede frame imediato; o drain devolve ao draw antes de consumir o
  delta seguinte;
- deltas seguintes respeitam janela máxima de 16 ms;
- cada iteração reduz no máximo 32 eventos de controle e 1.024 de stream; ao
  atingir o teto, rearma o wake antes de devolver o controle ao input/render;
- completion/error pede frame imediato;
- spinner, streaming caret, progress rail e tool progress usam `FrameClock`;
- motion ativo usa 20 fps nominais (tick de 50 ms) para shimmer cossenoidal, pulso suave e entrada de hairline; não tentar 60 fps sem medição;
- welcome-only é estática e não agenda redraws periódicos;
- reduced motion ou motion desativado elimina ticks ambientais e caret animado;
  enquanto a ActivityRail estiver visível, um `StatusTick` semântico de 1 Hz
  ainda atualiza elapsed, o relógio das tools em execução e o marcador de
  espera de retry/cancelamento; modal cobrindo a superfície suspende ambos;
- sem animação/status visível e sem estado dirty, não existe timer periódico:
  no Windows, o runtime bloqueia em `WaitForMultipleObjects` sobre input do
  console + evento waitable sinalizado pelos producers das lanes; input/resize
  e bridge events acordam imediatamente, sem polling;
- toast visível participa somente com seu deadline exato de expiração; não
  reintroduz polling periódico no estado ocioso;
- quando há delta coalescido pendente, seu deadline restante participa do mesmo
  wait do console/wake; timeout descarrega o chunk antes de qualquer novo wait;
- backpressure suspende frames não urgentes e reduz primeiro motion ambiental;
- ao drenar stdout, emitir o frame mais recente, não cada frame perdido.

### 10.4 Pseudocódigo

```rust
loop {
    let action = scheduler.next_action().await;
    let effects = reduce(&mut state, action);
    effect_runner.spawn_all(effects);

    if render_scheduler.should_render(&state.revisions) {
        let view = ViewModel::derive(&state);
        let plan = layout_engine.plan(&view, surface.size());
        surface.draw(&view, &plan, &mut render_context)?;
        render_scheduler.commit(state.revisions);
    }

    if state.surface.shutdown_ready() {
        break;
    }
}
```

## 11. Modelo de blocos

### 11.1 Estrutura comum

```rust
pub struct Block {
    pub id: BlockId,
    pub source: BlockSource,
    pub created_seq: u64,
    content_generation: u64,
    cache_identity: u64,
    pub display: BlockDisplayState,
    kind: BlockKind,
}
```

`kind`, `content_generation` e `cache_identity` não são superfícies públicas de
mutação. Leitura usa getters imutáveis; toda alteração de conteúdo passa por
métodos tipados que incrementam `content_generation`. `cache_identity` distingue
instâncias criadas separadamente mesmo quando ID e geração coincidem. A coleção
de blocos em `AppState` também é append-only fora do reducer e rejeita IDs
duplicados.

### 11.2 Variantes

```rust
pub enum BlockKind {
    User(UserBlock),
    QueuedUser(QueuedUserBlock),
    Assistant(AssistantBlock),
    Thinking(ThinkingBlock),
    ToolCall(ToolCallBlock),
    ToolResult(ToolResultBlock),
    System(SystemBlock),
    Compaction(CompactionBlock),
    Plan(PlanBlock),
    InteractionRequest(InteractionRequestBlock),
    Activity(ActivityBlock),
    Error(ErrorBlock),
    Custom(CustomBlock),
}
```

`ReceiptBlock` (variante `Receipt` no código) é uma linha imutável de fim de
turno (arquivos, linhas, comandos, duração, desfecho), derivada dos blocos do
turno; altura fixa de uma row e cópia (Ctrl+Y) em texto simples.

`QueuedUserBlock` preserva o texto integral, posição FIFO, timestamp e estado
`queued`; ele vira `UserBlock` somente quando o harness emitir o evento de
consumo. `PlanBlock` mostra a versão aguardando aprovação ou o resultado da
execução. `InteractionRequestBlock` preserva ID, tipo input/approval,
pergunta/summary, opções, flag `persisted` e `response_pending`; seu lifecycle
só termina por acknowledgement correlacionado. `ActivityBlock` é a projeção
comum de tool, MCP e child.

### 11.3 Display state

```rust
pub struct BlockDisplayState {
    pub fold: FoldState,
    pub lifecycle: BlockLifecycle,
    pub selected: bool,
    pub search_match: Option<SearchMatchState>,
}

pub enum FoldState { Auto, Collapsed, Expanded }
pub enum BlockLifecycle { Pending, Streaming, Complete, Failed, Cancelled }
```

`Auto` é resolvido por tipo e contexto:

- user: expanded;
- queued user: expanded with muted `queued` state and FIFO position;
- assistant: expanded;
- thinking: collapsed, header + preview de no máximo três linhas físicas; o
  header não conta nesse limite e o preview usa o mesmo wrap Unicode da
  medição; no contrato corrente, esse preview é a cauda de no máximo duas rows
  e só aparece enquanto o lifecycle está `Streaming`; antes do wrap, a entrada
  é limitada aos 256 grafemas finais sem cortar clusters Unicode;
- tool call: summary de uma linha;
- tool result: collapsed quando grande, expanded quando curto/error relevante;
- system/compaction: collapsed com summary;
- plan: expanded when awaiting approval, collapsed after approval;
- activity: one-line summary, expanded in-place;
- error: expanded.

### 11.4 Regras de tool blocks

Cada tool call mostra:

- glyph de lifecycle;
- verbo da tool: gerúndio em execução ou cancelada, passado ao concluir ou
  falhar (`Lendo`/`Leu`, `Editando`/`Editou`…); um comando dispensa o verbo e
  lê como ele mesmo (`$ comando`, `! comando` para o shell do usuário); demais
  tools e blocos restaurados mantêm o nome;
- alvo resumido seguro logo após o verbo, sem o prefixo `chave=`: caminho,
  `$ comando` no shell, padrão entre aspas na busca;
- tamanho da edição do `patch` como `+N -M` (linhas alteradas por edit,
  descontadas as linhas comuns no início e no fim), colorido por
  `diff_add`/`diff_remove`;
- no corpo expandido de um `patch` bem-sucedido, o diff aplicado antes do
  recibo: `@@ caminho:linha` (linha no arquivo final, em `muted`) e as linhas
  `- ` e `+ ` em `diff_remove`/`diff_add`, até 400 linhas por chamada e 1.000
  caracteres por linha, com `@@ diff truncated` além disso;
- duração;
- status;
- progress curto;
- hint de expand/cancel quando aplicável.

Output integral não é duplicado na TUI. `ToolResultBlock` mantém um
`ContentHandle`; o renderer acessa apenas preview materializado. Expandir pode
emitir `UiCommand::RequestContentPage`. O harness responde com
`UiEvent::ContentPageLoaded`; páginas são anexadas somente se handle/cursor
e request ID corresponderem ao request pendente. Uma resposta stale, duplicada
ou fora de ordem é ignorada. Cada página possui no máximo 16 KiB em fronteira
UTF-8; o store do harness é limitado a 128 outputs, 2 MiB por output e 8 MiB
no total, sempre depois da redação. A TUI retém somente preview e páginas
explicitamente materializadas, limitadas a 2 MiB por bloco.

A identidade efetiva na TUI é `(run_id, ToolBatchId, ToolCallId)`: o bridge
aplica namespace a batch e call por run tanto no worker assíncrono quanto na API síncrona.
Logs legados sem IDs recebem identidade sintética determinística ancorada no
`seq` do `ToolStarted`; o executor legado emitia Start/Output/Finished em três
sequências consecutivas. Sufixo órfão ou terminal duplicado não altera um bloco:
gera diagnóstico e solicita resync; somente o primeiro terminal fixa duração e
outcome visual.

#### 11.4.1 Agregação visual por turno

Ferramentas restauradas de sessão são blocos individuais recolhidos com a marca
`history`, símbolo neutro e argumentos/resultados consultáveis por Enter. Não
participam dos grupos de sucesso nem das contagens operacionais atuais, pois o
transcript salvo não preserva um outcome individual ou duração confiáveis.

Cada resposta do provider possui um `ToolBatchId`; suas calls executam
serialmente na ordem recebida. Calls concluídas com sucesso são agregadas
**somente para apresentação** quando são consecutivas no transcript
(independente do `ToolBatchId` e do nome), porque um turno com uma tool
por batch empilhava `✓ shell` em rows separadas:

```text
✓ Read 3 files, Ran shell · 42ms               Enter details
```

O modelo de blocos continua preservando cada call, argumento, resultado,
duração e `ContentHandle` individual. A projeção agregada não concatena outputs
e não altera replay, telemetria ou contabilidade.

Ao expandir, o header permanece e os membros aparecem em ordem original com
nome, argumentos seguros, duração e preview; o `ToolCallId` é identidade
interna e não aparece, nem a prévia que só repete o alvo. A expansão não busca
outputs automaticamente; cada `ContentHandle` continua pertencendo ao membro.
Enter no membro abre os detalhes e solicita páginas pelo contrato individual
existente. O estado do cabeçalho é independente do estado desses detalhes.

Regras normativas:

- o grupo termina em prosa, prompt ou cancelamento; uma failure não o quebra
  quando o trecho tem ao menos um sucesso. Pensamentos concluídos entre tools
  são pontes e aparecem nos detalhes do grupo, onde podem ser abertos.
  `ToolBatchId` distinto **não** quebra o grupo;
- argumento/target não aparece na row agregada; fica nos detalhes;
- o header usa resumo verbal (`Read 3 files`, `Ran shell`, `Edited`), não
  `N tools · name ×N`; se a largura não comportar, degrada para
  `✓ N tools · duração`;
- duração total só aparece quando todos os membros possuem duração conhecida;
- pending e running ocupam row própria enquanto estiverem ativos;
- uma call que acaba de concluir com sucesso permanece na própria row por 249 ms,
  a mesma janela da ênfase, e só então entra no grupo; reduced motion agrega no
  mesmo frame. `Enter` continua no grupo lógico, mesmo durante essa janela;
- uma failure dentro do grupo nunca some numa contagem: o grupo recolhido
  mantém uma row por failure, um passo para dentro do header, com a razão curta
  e `×N` para repetições idênticas consecutivas; quando a mesma chamada (nome e
  argumentos) conclui com sucesso depois no grupo, a row encolhe para alvo,
  primeira razão e `depois passou`, com o `✕` recuado. Failures sem sucesso no
  trecho e cancelled ocupam row própria com razão curta; um alvo reconhecido
  (caminho, comando, padrão) pode aparecer ajustado à largura, com prioridade
  menor que a razão; segmentos `key=value` desconhecidos e telemetria (`out `,
  `err `) não entram na row colapsada; comando/target completos ficam na
  expansão;
- a row concluída recolhida omite `exit 0` e o recibo textual de
  `patch`/`write`, já expressos pelo `✓` e por `+N -M`; a expansão conserva o
  resultado integral;
- quando uma call running conclui com sucesso, ela pode ser incorporada ao grupo
  do próprio batch sem atravessar failure/cancel;
- o glyph ocupa a coluna da rail; o texto da tool começa no mesmo eixo das
  mensagens;
- `Enter` no cabeçalho expande/recolhe o grupo inline, sem overlay e sem scroll
  aninhado; no membro, abre/recolhe seus detalhes ou solicita a próxima página;
- em live edge, `Enter` simples com composer vazio ativa diretamente o último
  bloco recolhível visível; não exige um `Up` preparatório e não muda o scroll;
- a expansão é completa e pode crescer verticalmente porque só ocorre por ação
  explícita; nenhum dado é truncado.

### 11.5 Custom blocks

Somente em M5:

```rust
pub struct CustomBlock {
    pub schema_version: u16,
    pub renderer_id: Arc<str>,
    pub payload: serde_json::Value,
    pub fallback_text: Arc<str>,
}
```

Sem renderer registrado, usar `fallback_text`. Custom renderer não recebe
terminal handle nem `AppState` mutável.

## 12. Pipeline de renderização

### 12.1 Estágios

```text
Block content
→ parse Markdown/ANSI control-safe
→ syntax highlight
→ logical lines
→ wrap por largura
→ BlockOutput + metadata
→ Entry chrome/padding/accent
→ viewport clipping
→ overlay composition
→ frame buffer
→ backend diff/flush
```

### 12.2 BlockOutput

```rust
pub struct BlockOutput {
    pub lines: Arc<[Line<'static>]>,
    pub logical_line_map: Arc<[LogicalLineRef]>,
    pub hit_regions: Arc<[HitRegion]>,
    pub copy_joiners: Arc<[CopyJoiner]>,
    pub measured_width: u16,
    pub generation: u64,
}
```

`copy_joiners` preserva a diferença entre quebra lógica e quebra visual. Copiar
texto reconstruirá linhas originais, não incluirá glyph de continuação.

### 12.3 Caches

#### ParseCache

Chave:

```text
(BlockId, content_generation, markdown_mode, highlight_theme)
```

Valor: logical styled lines antes de wrap.

#### WrapCache

Chave:

```text
(ParseKey, available_width, fold_state)
```

Valor: `BlockOutput`.

#### LayoutCache

Chave:

```text
(viewport_width, viewport_height, theme_revision, fold_revision,
 todo_dock_state, inspector_state, overlay_revision)
```

Valor: `LayoutPlan` e heights conhecidos.

### 12.4 Limites de cache

Todos os caches são LRU/bounded:

- ParseCache: por bytes aproximados;
- WrapCache: por número de rows + bytes;
- LayoutCache: poucas entradas recentes;
- image decode cache: por bytes;
- syntax definitions: inicialização lazy única.

Eviction nunca remove conteúdo fonte, apenas derivação reproduzível.

Budgets iniciais:

| Cache | High-water | Low-water |
|---|---:|---:|
| ParseCache | 16 MiB | 12 MiB |
| WrapCache | 32 MiB ou 100.000 rows | 24 MiB ou 75.000 rows |
| LayoutCache | 16 plans | 8 plans |
| image decode cache | 64 MiB | 48 MiB |

Ao cruzar qualquer high-water, evictar LRU até o low-water correspondente. Se
um único item exceder o budget completo, não cacheá-lo.

### 12.5 Matriz de invalidação

| Mudança | Parse | Wrap | Layout |
|---|---|---|---|
| novo delta de texto | invalida bloco | invalida bloco | atualiza height |
| largura | preserva | invalida | invalida |
| theme de syntax | invalida code blocks | invalida dependentes | invalida |
| theme só de chrome | preserva | preserva quando linhas não embutem cor | invalida |
| fold | preserva | invalida bloco | invalida |
| scroll offset | preserva | preserva | recalcula clipping |
| focus | preserva | preserva | repaint de chrome |
| overlay | preserva | preserva | recompõe overlay |

## 13. Virtualização e scrollback

### 13.1 M1

M1 pode somar heights linearmente porque o corpus inicial é pequeno. Mesmo
assim, só renderiza blocos que intersectam a viewport.

### 13.2 M2 final

Introduzir `HeightIndex` com prefix sums:

- key por `BlockId` e wrap width;
- height exata quando medida;
- estimate conservadora quando ainda não medida;
- busca do primeiro bloco visível em `O(log n)`;
- lookup de prompt/anchor em `O(1)` por mapa `BlockId → (prefix,height)` criado
  durante o mesmo rebuild `O(n)` do índice;
- updates de height em `O(log n)`;
- anchor estável por `(BlockId, row_offset)`.

Ao mudar largura:

1. capturar anchor atual;
2. invalidar heights daquela width;
3. medir primeiro a região do anchor;
4. reconstruir prefix sums em budget de trabalho;
5. reposicionar anchor;
6. medir off-screen apenas sob demanda.

Isso evita salto para o início durante resize.

### 13.3 Estados de scroll

```rust
pub struct ScrollAnchor {
    pub block_id: BlockId,
    pub row_offset: u64,
}

pub enum FollowMode {
    LiveEdge { prompt_id: Option<BlockId> },
    Pinned(ScrollAnchor),
    Top,
}
```

Novo turno em `LiveEdge` grava o prompt corrente. Enquanto prompt + resposta
cabem na viewport, o prompt permanece no topo útil e linhas restantes ficam
livres; após overflow, `LiveEdge` acompanha a cauda. O primeiro scroll para cima
saindo desse page-fill entra em uma página histórica completamente preenchida,
para append posterior não ocupar linhas vazias de uma viewport pinned.
O renderer usa obrigatoriamente `HeightIndex::metrics(...).viewport_start`; não
recalcula `LiveEdge` como bottom. A row de separação entre turnos conta na altura
total, mas a âncora do `prompt_id` começa no label do usuário, nunca no separador.

`Pinned` resolve `(BlockId,row_offset)` contra o `HeightIndex`, nunca distância
do fim. Append incrementa `unseen`, mas não move o anchor. Resize reconstrói
heights na largura final — incluindo a coluna reservada pela scrollbar — e
clampa `row_offset` à altura medida; anchor removido degrada para `Top`. `Home`
vai a `Top`; `End` volta a `LiveEdge` sem prompt preso.

| Estado | Evento | Próximo estado |
|---|---|---|
| LiveEdge | novo bloco/delta que cabe | LiveEdge, prompt no topo útil |
| LiveEdge | overflow | LiveEdge, cauda visível |
| LiveEdge | scroll para cima | Pinned(anchor histórico, 0 unseen) |
| Pinned/Top | novo bloco | mesmo anchor/top, unseen +1 |
| Pinned/Top | End | LiveEdge |
| Pinned | scroll até final | LiveEdge |
| qualquer | session replace | LiveEdge |

## 14. Layout responsivo

### 14.1 Regiões fullscreen

```text
  SLIM · cwd
  Conversa na coluna de leitura                 Inspector?
  Todo compacto, quando existir
  ╭──────────────────────────────────────────╮
  │> draft                                   │
  ╰──────────────────────────────────────────╯
  Auto · model (effort) · ctx ~42%
  ⠋ Atividade atual · elapsed · Esc parar     (ocioso: / comandos · Shift+Tab modo)
```

O workspace ocupa toda a largura disponível do terminal. Conversa, composer,
atividade, perguntas e footer compartilham essa faixa, com inset de uma célula
no chrome. O inspector docked divide o workspace sem centralização ou teto de largura.
Alturas, wrap, scroll, seleção e cursor usam a largura real dessas regiões.
Campos de texto com foco exibem o cursor nativo em barra piscante, inclusive
chave de API, busca, paleta e filtro de modelos. O terminal controla a piscada;
não há timer de redesenho para o cursor. Placeholders mantêm o cursor no início
do campo; segredos permanecem mascarados. Menus sem edição e operações de login
em andamento ocultam o cursor. Ao sair, restaura-se a forma padrão do terminal.
Conversas que cabem crescem a partir da entrada, com uma row de respiro; o
histórico longo preserva o page-fill e a âncora de leitura existentes.

`SessionRail` mostra apenas `SLIM · cwd`, quando há transcript, cwd informativo,
largura >=80 e altura >=12. Cwd trivial, welcome e emergência não gastam essa
row. Contexto fica no footer; nenhuma rail repete contadores ou estado READY.

A ActivityRail não ocupa row própria (revisão de 03/10/2026): é a última row
do rodapé enquanto há execução ou atividade, seguida dos controles que couberem.
Mostra fase e elapsed reais; near-limit continua warning. O indicador é o spinner
braille de dez quadros, um por tick de 83 ms (§1.2, revisão de 28/09/2026).
Com o cabeçalho Thinking visível, quem anima é a célula desse cabeçalho, nunca
os dois. Tools no transcript mantêm marcadores estáticos e mostram o relógio de
segundos da chamada. Modal/input capturando navegação pausa a animação. Estado
crítico e cancelamento migram para o footer quando a atividade não cabe.

### 14.2 Breakpoints

| Largura | SessionRail | Inspector | Operational bar |
|---:|---|---|---|
| `<80` | oculta | overlay central/full-height | contexto compacto |
| `80–99` | transcript + altura ≥12 | overlay central/full-height | atalhos sem contexto |
| `100–139` | transcript + altura ≥12 | drawer temporário que reduz scrollback | atalhos sem contexto |
| `≥140` | transcript + altura ≥12 | drawer simultâneo opcional | atalhos sem contexto |

Nenhum inspector abre automaticamente, inclusive em terminais largos. Os atalhos abrem e fecham os painéis sob demanda.
Os breakpoints acima valem para Diff, Activity, Session Tree e Diagnostics. Eles
**não alteram o Todo**.

### 14.3 Todo dock

Quando existe Todo ativo, o dock ocupa toda a largura imediatamente acima do
composer. Não é sidebar, drawer nem overlay.

| Condição | Altura do dock | Conteúdo |
|---|---:|---|
| sem Todo ativo | 0 rows | dock ausente |
| Todo ativo, compacto por padrão | 1 row | progresso + bloqueios + item ativo |
| Todos concluídos/cancelados | 1 row | resumo recolhido; Ctrl+T expande |
| terminal com altura `<10` | 1 row | progresso + item ativo truncado |
| estado expandido | até 6 rows | resumo, lista navegável e rodapé de navegação/atualização |

Regras:

- mesma posição em qualquer largura; começa compacto, e atualizações mantêm
  a escolha manual de expansão/recolhimento;
- expandir faz reflow do scrollback; nunca cobre conteúdo;
- items não fazem wrap no modo compacto; usam ellipsis;
- `Ctrl+T` alterna compacto/expandido;
- `Alt+T` entra/sai do foco do dock sem alterar o rascunho; `↑↓`, PageUp/PageDown,
  Home/End navegam; `←→` percorrem títulos longos; Tab/Enter devolvem o foco;
  `Esc` no dock recolhe sem cancelar a execução; Ctrl+C continua cancelando;
- no expandido, a tarefa ativa ocupa uma linha própria; o cabeçalho separa
  concluídas, andamento, bloqueadas e canceladas (excluídas do denominador);
- o rodapé informa itens fora da vista e, durante a execução, idade da última
  mudança recebida. Eventos idênticos não renovam essa idade. Identidade estável
  preserva a seleção; logs antigos sem ID continuam aceitos;
- atualizações por ID aceitam `reason` opcional (até 1.024 bytes), persistido no
  ledger e exibido ao lado do título; uma nova atualização sem motivo o limpa;
- títulos e motivos são sanitizados e truncados com reticências; pendentes mantêm contraste,
  bloqueadas usam cor de erro, concluídas/canceladas ficam atenuadas;
- uma tarefa in_progress com execução parada é apresentada como execução parada,
  sem modificar seu estado persistido;
- conclusão/cancelamento de todos os items recolhe automaticamente se não houver preferência manual; Ctrl+T permite reabrir a lista;
- o dock é projeção de `TodoState`, nunca autoridade paralela;
- mudança de Todo chega como `UiEvent::TodoChanged`, incrementa
  `revisions.status` e persiste no event log do harness; não exige um novo
  bloco de chat a cada atualização.
- o runtime orienta transições por lote e revisão final. Ao criar/alterar tarefas
  ainda abertas, antecipa a orientação de reconciliar estados junto do trabalho
  independente, no próximo turno já necessário. Após quatro lotes sem mudança,
  pode lembrar novamente (máximo duas orientações por execução, somadas).
  Antes de uma resposta final normal com tarefas pendentes/em andamento, pede
  uma revisão, uma única vez, dentro do limite de turnos. Nunca deduz conclusão
  a partir de um comando bem-sucedido nem amplia o objetivo do usuário.

### 14.4 Altura

Prioridade quando a altura diminui dentro do mínimo suportado (`40×8`):

1. preservar ao menos uma row editável do composer e a operational bar mínima;
2. reduzir rows de metadata; ocultar SessionRail;
3. remover divider do Todo expandido (o compacto não tem);
4. reduzir Todo dock de duas para uma row, depois ocultá-lo;
5. entregar todo espaço restante ao scrollback;
6. overlays aplicam scroll interno.

Em altura `>=16`, o composer cresce sem animação até cinco rows de conteúdo
(sete com borda). Entre `8–15`, preserva uma row de conteúdo no box de três
rows. A row compacta sem box existe somente no layout de emergência abaixo de
`40×8`. Largura/altura suportadas abreviam label e atalhos antes de consumir o
scrollback.
Nunca renderizar área negativa ou usar `saturating_sub` para esconder erro de
layout. O planner valida invariantes e retorna layout de emergência explícito.

### 14.5 Layout de emergência

Para terminal menor que 40×8:

- esconder SessionRail e inspector; a atividade segue na row do rodapé;
- manter Todo ativo em uma linha truncada;
- uma linha de operational bar mínima;
- uma linha de composer sem box;
- scrollback no restante;
- remover ambient motion;
- toast: “terminal muito pequeno”; sem panic.

## 15. Componentes

### 15.1 Footer operacional

O footer fica imediatamente abaixo do composer, na mesma coluna e alinhado à
esquerda. O estado comum usa duas rows (modo+modelo/esforço/contexto, controles)
quando a altura permite; alturas menores oferecem uma row priorizando
fase/cancelamento, login ou live edge. Informação adicional deve justificar
qualquer altura extra. O planner reduz metadata antes de sacrificar a edição.
Durante execução a última row é a da atividade seguida de `Esc parar`, e
depois do primeiro Esc, `Esc forçar`; `Ctrl+C` continua cancelando sem ocupar o
rodapé. Pinned conserva unseen / End latest também durante o run. Ocioso, o
rodapé mostra `/ comandos · Shift+Tab modo · Ctrl+C sair`; o desfecho da última
execução só aparece quando pede ação (interrompida, falhou ou com pendências). O valor ativo usa
accent, enquanto descrições e atalhos usam texto secundário.

O nome do modelo é abreviado por células/graphemes, preservando esforço e
contexto quando cabem. Modelo e esforço só aparecem após autenticação.
`ctx --` é omitido; ~ continua distinguindo estimativa de uso confirmado.
O contexto vem da request real, e nenhum estado visual altera o accounting.
`model_metadata` e `footer_lines` compartilham a projeção entre as superfícies.
O contorno do composer contém somente metadata contextual do draft (pergunta,
imagens e linhas), alinhada à esquerda, sem repetir modo ou modelo.

No headless texto, a resposta é a primeira saída humana. `--verbose` acrescenta
depois dela stop, usage e timeline de tools derivada dos eventos já redigidos
(nome, status, contagem e duração), sem argumentos nem outputs; a única exceção
é a linha de falha (`✕`), que inclui a primeira linha redigida do output/preview
do mesmo call_id como razão curta. Na TUI, a prévia prioriza a rejeição de todo
e stderr/stdout de shell sem sucesso; o output integral permanece nos detalhes. JSONL permanece
byte-stable; `--verbose --jsonl` é inválido.

```text
⠋ Pensando · 8s · Esc parar
```

`SLIM` aparece no empty state, não como branding permanente no footer. O footer
idle é estático; somente o spinner operacional existente anima, congelando sob
reduced motion sem alterar layout.

### 15.2 ScrollbackView

Responsabilidades:

- localizar faixa visível;
- pedir outputs ao cache;
- compor block chrome;
- produzir hit regions;
- mostrar live-edge/unseen indicator;
- fornecer seleção/copy/search.
- renderizar input/approval como bloco inline: pergunta/summary, opções ou hint
  `Y approve · N reject`, estado persisted/ephemeral e ack aceito/rejeitado;
- `ask_question` pendente: dropdown apoiado na borda superior do composer, na
  largura dele e sem título (mesma silhueta dos popups `/` e `@`); o texto
  quebra em até 72 colunas e o hint de teclas fica no rótulo do composer;
  `1`–`5` selecionam sem aparecer no chrome. Ao digitar resposta livre, o foco
  permanece em `Outro...`. Após ack, registro de duas linhas na grade do
  transcript: `  ? pergunta` e `  → resposta` (marcadores na coluna 2).
  A opção com foco mantém `>` e fundo neutro de seleção nas linhas de label
  e descrição, sem animação adicional nem dependência exclusiva de cor.

Não interpreta `AgentEvent`; recebe blocks já materializados.

A seleção de teclado é o `BlockId` recolhível na `ScrollAnchor` estável,
nunca um índice efêmero. `Up`/`Down`/`PageUp`/`PageDown` continuam movendo a
âncora; o primeiro `Up` vindo de live edge ancora somente o último bloco
recolhível ainda visível. Quando todo o transcript cabe no viewport, os
movimentos seguintes percorrem esses blocos sem deslocar artificialmente a
tela. Sem bloco recolhível visível, o scroll row/page existente é preservado e
nunca salta para conteúdo histórico. `End` limpa o foco e retorna
ao live edge. Reflow por fold/resize preserva o `BlockId` selecionado e mantém
o `row_offset` dentro da nova altura.

#### 15.2.1 Grade, largura e espaçamento

- user e assistant compartilham a surface principal; metadata (thinking/tools)
  usa `muted`, resposta usa `text` com headings cromáticos; sem card por mensagem;
- prompt do usuário começa ao lado do marcador, `  ● texto`, sem row de rótulo
  (§1.2, 13/11/2026), sobre a banda `user_prompt_bg`, que cobre só as rows de
  texto — a row de ar fica fora dela; a primeira row e as continuações têm o
  texto na coluna 4;
- somente o marcador recebe realce bold por 249 ms após envio, usando a
  transição existente; depois fica estático em accent/dim. Reduced motion
  usa o estado estático desde o início; NO_COLOR usa `*` sem cor;
- após o corpo do user há exatamente uma row vazia, na surface e não na banda,
  antes de thinking, tools ou assistant; `HeightIndex` conta corpo e separador;
- o primeiro que o agente emite depois do prompt (pensamento, tool ou prosa)
  é precedido por `● Slim ─────` (rótulo em `assistant_accent`/bold e régua em
  `border` na mesma row), no canal do marcador do prompt;
  o cabeçalho fica direto sob a row que termina o prompt e só traz row vazia
  própria quando o bloco anterior não é um prompt. O restante do turno não
  repete o cabeçalho. Cancelamento/falha em qualquer trecho de prosa do turno
  permanece indicado nele, em estilo secundário. A prosa do agente começa na
  coluna 4, como o corpo do prompt. H1 permanece em `assistant_accent`. Medição
  (`leading_rows`), materialização, caches e projeção textual derivam o
  cabeçalho da mesma função sobre os vizinhos;
- thinking ocupa uma row: concluído, `▸ Pensou · 2.0s` em `reasoning_accent`
  (`Pensou ×N` agrupado); `▾` indica expandido; seleção mostra
  `Enter expandir`/`Enter recolher` se couber. Em streaming,
  `{spinner} Pensando · Ns · …` leva na mesma row as palavras mais recentes,
  com espaços dobrados, cortadas pela esquerda com `…`, em itálico
  `reasoning_dim`, até 96 células. O corpo completo, com inset de quatro
  células, só aparece com `fold == Expanded`;
  `FoldState::Auto` conta
  como colapsado; bloco omitido se reasoning vazio;
- tools colapsados ocupam uma row: glyph de lifecycle discreto, resumo verbal
  do grupo (`3 leituras, 1 comando`) ou o nome da call isolada, e duração em
  `muted`; concluídos não exibem `command=` nem telemetria, mas mantêm o alvo,
  o tamanho de uma edição e o primeiro segmento do resultado
  (`✓ Leu src/parser.rs · fn parse() · 1.2s`), salvo em `patch`/`write` e
  quando o resultado é só `exit 0`; tools ativas
  mantêm nome e progresso (num comando, a última linha de saída; o limite só a
  partir de 80% dele) e tools falhas mantêm uma razão curta
  redigida, sem telemetria `key=value`. Toda summary ocupa exatamente uma row
  física: o comando perde largura primeiro. Args e output completos só aparecem expandidos; `Enter
  details` à direita quando cabe **somente** no grupo selecionado ou no último
  grupo colapsado do run ativo;
- prosa Markdown faz soft-wrap no último limite de palavra disponível; código,
  URLs e tokens sem ponto de quebra maior que a largura continuam em hard-wrap;
- uma quebra suave no texto Markdown equivale a espaço; quebras explícitas
  (dois espaços ou barra invertida no fim da linha) e linhas de código são preservadas;
- o primeiro fragmento nomeado de tool call troca a atividade para
  `Preparing tool · <name>` e fecha apenas o caret visual do assistant; a
  publicação/execução da tool continua dependente do terminal autoritativo;
- footer `ctx`: percentual inteiro com piso de 1% quando `tokens > 0`;
- dentro de um turno, thinking e tools são adjacentes; somente o primeiro
  bloco do agente abre o turno com o cabeçalho `● Slim`, e uma row vazia separa
  prosa de trabalho nos dois sentidos;
- antes de todo `User` posterior ao primeiro há exatamente uma row física vazia,
  medida pelo `HeightIndex` e materializada pelo renderer; o primeiro user não
  recebe espaçamento superior;
- mensagens usam a largura útil do scrollback em toda a largura disponível
  do terminal (§14.1), sem balões individuais estreitos;
- headings Markdown removem os marcadores visuais `#`/`##`/`###`: todos usam
  `heading_accent` em negrito e só o H1 leva sublinhado; links usam
  `link_accent`; a resposta permanece em `text` e a narração entre chamadas em
  `secondary_text`;
- blocos Markdown de nível raiz (heading, parágrafo, lista, código, quote,
  tabela, hr) têm exatamente uma row vazia entre si, exceto a lista que segue um
  parágrafo sem linha em branco na fonte (`**O que mudou**` e logo abaixo
  `- item`), que fica colada a ele como rótulo; itens de lista não ganham
  gap extra; código dentro de um item começa em row própria, recuado sob o texto
  do item, com a régua depois do recuo; tabelas GFM que cabem alinham colunas;
  as largas usam campos com wrap;
- texto longo quebra na borda direita; linhas de continuação alinham com o
  texto, nunca com um rail. A exceção são citações e código, cuja régua `│`
  acompanha toda row física;
- inspector aberto e scrollbar reduzem a largura útil; não mudam a regra;
- timestamp aparece dim e alinhado à direita quando largura `≥100`; some abaixo
  disso. O instante continua metadata para replay/diagnóstico;
- duração de reasoning/tool pode aparecer junto do lifecycle; tokens/custo ficam
  agregados nas rails operacionais;
- scrollbar ocupa uma célula somente quando `total_rows > viewport_rows`; a
  largura útil é então remedida com `width - 1`; track é quase invisível, thumb
  tem mínimo de uma row e usa estilo muted em live edge/normal em pinned;
- code e diff fazem wrap sem perder texto. Tabelas que cabem ficam alinhadas;
  tabelas largas viram campos `header: valor`, preservando texto e sanitização.

### 15.3 Composer

Estado:

- rope/string buffer;
- cursor por grapheme;
- selection;
- preferred column;
- undo/redo bounded;
- history de prompts;
- completion state;
- paste state;
- attachments;
- draft revision.

Limites iniciais:

- draft/paste textual: 1 MiB; acima disso, recusar com mensagem e oferecer
  importação como attachment pelo harness;
- undo/redo: até 64 estados e orçamento de 8 MiB para histórico; digitação
  contínua agrupada, colagem atômica e limpeza ao enviar/limpar o rascunho;
- prompt history: 100 entradas, sem attachments binários;
- completion candidates: 500 antes de filtro/viewport;
- attachments: apenas metadata/handles na TUI.

Regras:

- em dimensão suportada (`width ≥ 40`, `height ≥ 8`), composer aberto no estilo `fx` com duas hairlines horizontais (`─` no topo e na base) alinhadas ao palco central (`band`, insetado em uma célula horizontal), sem paredes laterais nem cantos arredondados; contém uma row editável entre `8–15` rows de viewport e cresce até cinco rows de conteúdo em `height ≥ 16`;
- uma row sem hairlines existe somente no layout de emergência abaixo de `40×8`;
- composer/footer usam `surface` do transcript, sem faixa pesada, sombra ou
  gradiente;
- hairlines neutras (`border`, `warning` no modo `!`); foco sinalizado pelo
  glifo `❯ ` em `accent` (`> ` sob `ColorDepth::None`, `! ` no modo shell, muted
  quando ocioso);
- modelo/esforço/modo vivem no footer (§15.4); a hairline inferior carrega
  somente metadata do draft, embutida em `muted` com `──` à esquerda;
- depois da primeira mensagem, o composer vazio e focado mostra um placeholder
  `muted` após o prompt: nova tarefa quando ocioso, fila durante run. Welcome,
  pergunta pendente e anexos dispensam o placeholder; o cursor permanece no
  início do campo;
- topo, conteúdo e base usam o mesmo `Rect` e `width` integral (sem bordas
  laterais a descontar);
- texto digitado faz quebra visual pela largura disponível, sem inserir
  newlines no prompt enviado e sem separar graphemes; layout e cursor usam a
  mesma projeção de rows visuais;
- draft multiline continua permitido; a viewport vertical mantém a row visual
  do cursor visível e cresce até o limite de cinco rows de conteúdo. Paste
  tokens continuam representando payloads atômicos;
- Enter envia quando completion/modal não captura;
- Shift+Enter insere newline quando distinguível;
- Ctrl+Enter também insere newline como fallback Windows configurável;
- Alt+Enter envia como steer quando run ativo;
- paste multiline nunca envia automaticamente;
- draft é preservado se send falhar e quando um slash command é rejeitado
  localmente (modelo desconhecido, path ausente, compact sem auth), para
  correção e reenvio sem redigitar após o toast expirar;
- secret-looking paste não entra em telemetry.

Histórico, `@` e `!` (§1.2, revisão de 2026-09-28):

- `↑`/`↓` com composer vazio no live edge, sem popup, overlay ou modal,
  recuperam o prompt anterior/seguinte; `Esc` ou qualquer edição sai do recall;
  a viewport pinned continua navegando blocos com `↑`/`↓`;
- `@` no início de um token (fora de colagem) abre a lista de arquivos; a
  completação troca só o token (`Composer::replace_range`), preserva chips e é
  um passo de undo;
- `!comando` roda o shell do workspace do usuário somente no modo Auto, um por
  vez, fora de run/preparação; `!!` é prompt literal.

Bracketed paste é armazenado como `PasteSegment`, separado do texto digitado.
No caminho de teclas do ConPTY, CRLF pode chegar como Enter seguido de
Ctrl+Enter. Após um Enter identificado como quebra de burst, o Ctrl+Enter
adjacente em menos de 10 ms é absorvido para evitar linha duplicada, inclusive
entre drenagens da fila. Enter isolado e Ctrl+Enter posterior mantêm seus
comportamentos; essa heurística não recupera delimitadores perdidos pelo terminal.
O renderer mostra o conteúdo literal apenas quando ele cabe em uma row e não
contém newline. Caso contrário, mostra um segmento atômico:

```text
[Pasted Content 1925 chars]
```

`chars` conta Unicode scalar values, nunca bytes. O texto real permanece no
draft e é enviado integralmente. Cursor pula o segmento como uma unidade;
Backspace/Delete sobre ele remove o paste inteiro; `Ctrl+Z` restaura/remove a
operação inteira. Resize pode alternar entre literal e token sem alterar o
estado armazenado.

Quando o composer tem foco, `>` e cursor usam `accent`; a borda fica em
`border` em todos os estados. O background muda de `surface_alt` para
`composer_bg`; essa mudança é semântica e estável, não um flash. A borda nunca
pulsa nem alterna bold durante run. Streaming ativo
reserva uma célula no fim do assistant block para o caret `▌`; reduced motion e
estado completo mantêm a célula como espaço, sem reflow. O caret nunca entra no draft.

### 15.4 Sinais operacionais e ActivityRail

Uma chamada ainda em escrita reporta `Preparing tool · <nome> · <tamanho>`; a
rail troca só o tamanho quando a ferramenta é a mesma (sem novo `started_ms` nem
entrada no timeline) e o rodapé usa o mesmo rótulo quando a rail está oculta.

`ActivityRail` (desde 03/10/2026, a última row do rodapé) materializa a fase
transitória corrente: Thinking, Responding,
resumo verbal das tools em voo, awaiting input, elapsed e cancelamento no
footer. HTTP de conexão (`Connecting`, headers, first byte) e `AwaitingProvider`
aparecem como `Thinking` — o agente continua no turno, não “reconecta” aos
olhos do utilizador. `Retrying` e `Compacting` continuam literais quando o
evento traz esse detalhe. `Thinking` começa em `ThinkingStarted`; `Responding`
começa no primeiro `AssistantDelta`; `ToolEnded` entra em `AwaitingProvider`
(rótulo `Thinking`) até reasoning/texto novo ou outcome terminal. Silêncio e
timers nunca inventam uma transição de domínio.
`Retrying` só pode aparecer por evento real. Possui uma row e desaparece quando
deixa de ser acionável; `ActivityBlock` fica reservado a histórico persistido:

```text
○ Thinking · 15s
```

Tools em voo usam um resumo quieto (`Reading · 3 calls`, `Running command`,
`Reading, Searching`); o nome cru da ferramenta não ocupa a rail.
Na row do rodapé, o controle de parada vence a fase quando falta largura: a
fase é cortada com `…` antes de o controle sumir.

Em largura ≥72, `turn`/`reads`/`edits` só entram quando o uso atinge 80% do
limite e couberem integralmente; nesse caso o contador usa warning. A fase
comum usa texto e o indicador usa accent, sem sinalizar alerta.
Reads/edits referem-se ao lote atual. Os avisos de orçamento do harness continuam
existindo e não são suprimidos. O atalho `Ctrl+C cancel` permanece no footer.

Em `width ≥ 72 && height ≥ 12`, o rodapé usa **uma única barra dividida** no
estilo `fx`: à esquerda o metadado do modelo/esforço/`ctx` (ou a fase animada
com shimmer durante o run) e à direita os controles contextuais alinhados ao
extremo direito (com `gap ≥ 2` e prioridade sempre aos controles críticos).
Em viewports estreitos (`width < 72 && height ≥ 12`), mantém duas rows para
preservar `ctx` e `Esc`/`End` legíveis.

O clock ativo roda a 20 fps nominais (50 ms) e o spinner avança a cada 2 ticks
(100 ms, 10 passos/s). O
caret de streaming alterna a cada seis ticks (498 ms). O
elapsed deriva de `FrameClock.elapsed_ms - ActivityState.started_ms`, nunca de
`Instant` no AppState. Tool com
progresso conhecido usa `progress_track/progress_fill`; sem progresso conhecido,
usa spinner e elapsed, nunca barra falsa.

`FirstByte` significa apenas que o stream HTTP abriu, nunca uma resposta
semântica. Na ActivityRail aparece como `Thinking`; Diagnostics conservam
`Stream open · waiting for content` e os `elapsed_ms` de headers, primeiro
byte e primeiro conteúdo.
`Connecting` é exibido como `Aguardando resposta do provedor`: cobre cada
requisição até os cabeçalhos HTTP e não comprova abertura de uma conexão nova.
Retries mantêm tentativa/limite e motivo no inspector. O fato `provider.call.v1`
persiste `headers_ms` e `first_semantic_ms`, tempos desde o início da requisição,
com null quando a fase não ocorreu; registros antigos podem omitir os campos.
No protocolo Responses, a abertura/fechamento de um item `reasoning` publica
`ThinkingStarted`/`ThinkingEnded`. Heartbeats e comentários SSE não satisfazem o
deadline pré-semântico; após o primeiro evento semântico, continuam valendo os
limites idle e wall normais.

Enquanto `shell` está `Streaming`, a row expandida de forma transitória sempre
mostra resumo redigido e bounded do comando, o limite efetivo e um snapshot no
máximo a 1 Hz com última linha e bytes drenados de stdout/stderr. A drenagem
continua bounded e o callback não pode bloquear o processo. Ao concluir, a tool
volta ao contrato compacto de nome + duração, salvo expansão explícita.

Durante run, a ActivityRail pode mostrar o mesmo snapshot contextual vivo sem duplicá-lo em outra rail. Cada chamada ao provider — inclusive summary de compaction — publica antes do envio um `ContextSnapshot` com `request_id` derivado da sequence, window configurada e estimativa conservadora das mensagens + system prompt nativo + schema das tools. Chars de reasoning/assistant recebidos aumentam a estimativa monotonicamente dentro dessa request. `UsagePartial` soma contadores sem remover `~`; `Usage` terminal + `AssistantEnded` ainda permanecem aproximados, e somente o outcome final `RunCompleted` confirma o total exato. Usage null/incompleto mantém `~`; componentes numéricos isolados permanecem visíveis via `UsagePartial`, nunca são promovidos a exatos, e cache nunca armazena/reproduz usage billable. Completeness por componente acompanha o protocolo e também é persistida em `EventKind::UsagePartial` como knownness retrocompatível: no Anthropic, cache tokens sem `input_tokens` base não completam input; input e output completos geram marcador terminal aditivo zero. Usage é u64 end-to-end; overflow marca `UsageTotals.overflowed` em turns diretos e merges de compaction, mantém headless sem custo e TUI aproximada. Custo usa aritmética checked em u128 antes de uma divisão única e só é publicado com accounting terminal completo, outcome bem-sucedido e resultado representável em u64. Cache (máx. 4.096 eventos/entrada, 2 MiB/entrada, 128 entradas e 8 MiB total; replay cancelável) abandona captura incremental ao atingir o cap, compacta strings/vetores e contabiliza capacities realmente retidas, inclusive spare capacity do `Vec`; inclui configuração wire, query não secreta, headers semânticos e credential scope apenas hasheados, além de endpoint/model/messages/tools; tool-required não é cacheável. Codex preserva query no URL, envia output cap e normaliza `response.incomplete/max_output_tokens` como truncation. Provider sem usage final mantém `~`. Nova request é identificada por `run_id + request_id + window`, substitui o snapshot anterior e pode refletir queda após compaction; estimativa atrasada de run cancelada não cruza a próxima run. APIs diretas sem `AgentLoopConfig` também emitem snapshot, com window 0 (`ctx --`). Summary de compaction só substitui transcript após exatamente um stop textual normal canônico, nunca stop/evento de tool nem conteúdo pós-stop; usage já observado é publicado mesmo quando summary falha ou é cancelado. Um único Usage terminal tardio é permitido após stop e antes do fechamento; qualquer outro evento pós-stop ou usage após accounting terminal é inválido. Tool calls fragmentadas usam o mesmo normalizer no runtime e no bridge livre; cada call exige `id` ou `index` fornecido pelo provider, siblings malformados invalidam o payload inteiro e argumentos residuais precisam formar JSON válido. Sequence pública usa avanço checked e falha antes do request/evento quando não há espaço para snapshot e terminal obrigatório; ArtifactStore reserva a sequence antes de qualquer escrita em disco. Streams SSE de sucesso são limitadas a 64 MiB e 1 MiB por linha/payload; erros públicos do adapter são limitados a 512 caracteres. Credenciais em query entram no redactor cross-delta antes de runtime/TUI/persistência. Saída headless texto e JSONL expõe explicitamente `usage_complete` e `usage_overflowed`, além dos componentes conhecidos, para parcial/saturado nunca parecer exato.

O footer mantém o chip de modo, contexto, estado crítico, Goal curto e unseen
count. Modelo/esforço vivem no footer. Quando há Goal ativo,
mostra `active`, `paused` ou `blocked`, budget restante e
`verified`/`unverified`. Goal completo expande in-place no transcript, não vira
painel permanente.

### 15.5 TodoDock

`TodoDockState`:

```rust
pub struct TodoDockState {
    pub todo: Option<TodoView>,
    pub expanded: bool,
    pub selected_index: usize,
    pub scroll_offset: usize,
    pub revision: u64,
}
```

Render compacto:

```text
TODO 2/4  ◌ Rodar testes afetados
✓ Mapear fluxo · ✓ Corrigir deduplicação · ○ Revisar diff
```

O renderer corta cada row na largura disponível; não empurra o composer para
fora e não altera a largura do chat.

O Todo não possui cor de identidade própria. Contador é neutro; `✓` concluído
usa success, `◌` ativo usa warning, `○` pendente usa muted e `✕` falho usa error.

### 15.6 Inspector

`InspectorKind`:

```rust
pub enum InspectorKind { Diff, Activity, SessionTree, Diagnostics }
```

Cada inspector tem ViewModel próprio e comandos tipados. Nenhum lê estado
global por singleton.

O painel ativo possui rolagem independente da conversa. Setas, PageUp/PageDown
e Home/End navegam suas linhas; o painel indica a janela visível, e Esc devolve
o foco à conversa sem deslocar seu histórico. A posição deve ser limitada ao
conteúdo disponível antes de cada movimento, inclusive após chegar ao início
ou ao fim.

Activity e Changes usam marcador neutro e `history` para ferramentas restauradas,
assim como o transcript. `Complete` na restauração significa conteúdo disponível,
não confirmação de sucesso da ferramenta.

### 15.7 OverlayStack

```rust
pub struct OverlayEntry {
    pub id: OverlayId,
    pub kind: OverlayKind,
    pub capture: CapturePolicy,
    pub anchor: OverlayAnchor,
    pub size: OverlaySize,
    pub restore_focus: FocusTarget,
}
```

Stack visual e focus order são iguais. Overlay não-capturante não recebe tecla,
mas pode receber hit test quando explicitamente permitido.

Pickers (`/model`, `/resume`, `/rewind`, `/effort` e paleta `Ctrl+P`), dropdowns
(`/` e `@`) e overlays de aprovação/pergunta: painéis ancorados na base no estilo
Pi/`fx`, alinhados ao palco central de 96 colunas (margem lateral de 1 célula)
sobre `background`, mantendo a conversa visível acima. Dropdowns `/` e `@`
usam apenas hairline superior (`─`, com transição `sheet_top_rule` de 200 ms)
apoiada diretamente sobre a hairline do composer; aprovação/pergunta adicionam
um rail esquerdo `▏` em `border_focus`. Pickers usam apenas duas linhas
horizontais (`─` no topo e na base), espaçadores de respiro, prompt de filtro
`> `, seta `→ ` na linha focada (`focus_accent` de 166 ms), marca `✓ ` no item
ativo e no máximo 10 linhas visíveis na lista (altura justa ao conteúdo, sem
enchimento vertical nem trilhos tracejados). Enter age, Esc fecha; o filtro
captura texto e colagem. O painel de `/rewind` avisa que só a conversa volta.

Máximo de 16 overlays simultâneos. Ao atingir o limite, rejeitar o novo overlay,
registrar diagnóstico e manter o stack existente.

#### 15.7.1 Jobs de shell da sessão

`/jobs` abre um painel ancorado na base no estilo Pi (mesma medida de 96 colunas,
duas hairlines `─`, conversa visível acima), disponível também durante uma
execução/preparação. Lista cada ID, comando abreviado, origem (modelo/usuário),
estado textual, duração e exit code; vazio mostra `Nenhum job nesta sessão`.
↑/↓ e Home/End selecionam; Enter abre a saída redigida. O detalhe usa rolagem
independente (↑/↓, PageUp/PageDown, Home/End), segue o final com End e pagina
por cursor quando a saída excede a janela de 64 KiB. `i` interrompe com sinal
gracioso e escala após o prazo; `x` cancela a árvore; `c` copia somente o ID.
Esc volta à lista/fecha o modal, restaurando o composer e o draft intactos.
Mouse e paste ficam capturados; nenhum conteúdo executável é interpretado.

O rodapé exibe `N jobs · /jobs` quando houver jobs vivos, sem aumentar altura
e sem retirar controles críticos. Apenas mudanças semânticas provocam evento;
lista/detalhe vivos atualizam no máximo uma vez por segundo, sem spinner extra.
Cor é complementar ao estado textual; terminais estreitos truncam comandos e
mantêm ID/estado, modal adapta-se à área disponível, inclusive sem cor.
Conclusão notifica ID, exit code e duração, sem iniciar turno do modelo.

`!& COMANDO` inicia um job Auto, aparece na lista e libera o composer. `!`
continua foreground. Jobs sobrevivem entre prompts e compactações da sessão
no mesmo processo. Ao sair, trocar/retomar sessão ou `/logout`, um modal avisa
quantos jobs serão encerrados: Enter prossegue, Esc mantém a sessão. O host
encerra e aguarda workers também em desconexão/erro; o Job Object mantém a
proteção de órfãos no Windows. Reinício não preserva processos: metadata
retomada mostra `perdido` para um job antes ativo, com ID sem processo vivo.

#### 15.7.2 Servidores MCP (`/mcp`)

`/mcp` abre o gerenciador de servidores MCP como painel ancorado na base no estilo
Pi (mesma medida de 96 colunas de `/jobs` e `/model`, duas hairlines `─`, altura
definida pelo conteúdo, conversa visível acima, composer e draft intactos).
Também abre durante uma execução ou preparação: a leitura (lista, estados,
snapshots) continua viva, e toda ação que altera estado é recusada pelo host com
um aviso, sem entrar na fila de prompts (concluir ou dispensar um login já
aguardando o usuário continua possível). Enquanto o modal está aberto os toasts
ficam ocultos; o último aviso do host aparece numa **linha de aviso** dentro do
modal (uma row acima do rodapé, truncada, cor `secondary_text`) e some na próxima
ação. O host empurra um snapshot por mudança semântica e, com o modal aberto, no
máximo um por segundo; não há spinner nem tick de animação (§21.4: motion nunca
altera largura ou posição de texto).

**Estados.** Cada servidor está em exatamente um estado. O rótulo textual está
sempre presente; a cor é complementar e sem cor o significado vem do glifo e do
rótulo (§21.4).

| Estado | Glifo | Rótulo | Cor | Linha de ajuda (abaixo do alvo) | Ação principal |
|---|---|---|---|---|---|
| pronto | `●` | `pronto` | `success` | — | `Enter` testa |
| conectando | `◌` | `conectando` | `warning` | — | aguardar |
| desconectado | `◌` | `desconectado` | `muted` | — | `Enter` conecta |
| falhou | `✕` | `falhou` | `error` | primeira linha do erro, redigida, até 160 caracteres | `r` reconecta |
| desativado | `○` | `desativado` | `muted` | `desativado no slim.toml · a ativa` | `a` ativa |
| sem confiança | `!` | `projeto sem confiança` | `warning` | `definido pelo slim.toml do projeto · t confia no projeto (ou /mcp trust)` | `t` confia |
| requer login | `!` | `requer login` | `warning` | motivo redigido (1ª linha) + `l entra (ou /mcp login NOME)` | `l` entra |

`sem confiança` é o servidor definido (ou alterado) pelo `slim.toml` de um
workspace ainda não confiável: nada dele roda nem é lido enquanto durar. `requer
login` é o servidor HTTP com OAuth sem credencial válida (ou com escopo novo
pedido): nunca abre navegador sozinho. O fallback ASCII de §21.4 **não** está
implementado no overlay: ele usa só os glifos Unicode da tabela (`●`, `◌`, `○`,
`✕`, `!`) e o rótulo textual carrega o significado sozinho.

**Conteúdo de cada servidor.** Até quatro tipos de row, separadas do próximo
servidor por uma row vazia, com o marcador `>` na linha selecionada (texto em
`focus_text`):

1. título: `> ● nome · transporte · estado` (transporte `stdio` ou `http`);
2. métricas, só as conhecidas, separadas por ` · `: `N ferramentas` (servidor
   pronto), `N recursos` e `N modelos` (listagens já em cache; nunca dispara
   uma listagem só para exibir contagem; `Enter` e `r` a preenchem quando o
   servidor declara recursos) e `exposição gateway|direct|hidden` (sempre);
3. alvo: linha de comando ou URL sem credenciais, em `muted`, quebrado por
   palavras na largura do modal; nunca contém valores de `env` ou `headers`;
4. ajuda/erro do estado, na cor do estado, quebrado por palavras.

Texto vindo do servidor ou do ambiente passa por sanitização de terminal e pela
redação dos segredos registrados antes de chegar à UI.

**Ações e teclas.** Teclas simples, sem Ctrl/Alt (um Ctrl/Alt+tecla nunca dispara
ação por baixo do modal):

| Tecla | Ação | Vale para |
|---|---|---|
| `↑` `↓` `Home` `End` | selecionar | sempre |
| `Enter` | testar: conecta e conta ferramentas | qualquer servidor |
| `r` | reconectar | qualquer servidor |
| `x` | desconectar | qualquer servidor |
| `a` | ativar (se desativado) ou desativar | qualquer servidor |
| `l` | entrar (OAuth): abre o painel de login | transporte `http` |
| `o` | sair (apaga credenciais armazenadas), com confirmação | transporte `http` |
| `t` | confiar no projeto e recarregar | estado `sem confiança` |
| `d` `Delete` | remover do `slim.toml`, com confirmação | qualquer servidor |
| `R` | recarregar a configuração | sempre |
| `Esc` | fechar (para o watch de status) | sempre |

Confirmações (`d`, `o`) trocam o rodapé por `remover NOME? y/Enter confirma ·
n/Esc cancela` (ou `sair de NOME? …`); qualquer outra tecla cancela, e `Esc` só
cancela a confirmação. O rodapé mostra `n/total` e apenas as ações aplicáveis ao
servidor selecionado (`l`/`o` só em HTTP, `t` só em `sem confiança`, `a` troca
entre `ativar` e `desativar`); ele quebra por palavras e nunca perde a tecla de
fechar. `Enter testar` é sempre a primeira ação listada. Lista vazia mostra
`nenhum servidor configurado — /mcp add <nome> <comando>`.

`a` e `/mcp enable|disable` gravam `enabled` na **camada que define o servidor**
(o `slim.toml` do projeto quando ele define o servidor, senão o global),
preservando o resto da entrada (merge, não substituição); o arquivo é
reserializado, então as demais tabelas e valores ficam, mas comentários, ordem
das chaves e formatação se perdem. Um
servidor de projeto só desativado não exige confiança. O aviso do resultado
nomeia o arquivo alterado e o servidor volta a conectar (ou é desconectado) no
mesmo reload.

**Subcomandos.** Todos aceitam argumentos entre aspas no estilo shell (aspas
simples literais; aspas duplas agrupam e a barra invertida só escapa aspas
duplas, para sobreviver a caminhos Windows):

- `/mcp enable|disable <nome>`;
- `/mcp login <nome> [url-de-redirecionamento]` e `/mcp logout <nome>`;
- `/mcp trust [nome]` e `/mcp untrust [nome]`: a decisão vale para o projeto
  inteiro (chave: caminho canônico do workspace); o nome é opcional, o host o
  valida contra os servidores configurados (nome desconhecido não altera nada)
  e o repete no aviso; `untrust` grava "nunca" e silencia o aviso de início;
- `/mcp reconnect|disconnect|remove <nome>`, `/mcp reload` e `/mcp add …`
  (sem mudança).

Nome ausente mostra `Uso: /mcp …` como aviso e mantém o draft. Subcomandos que
alteram estado são despachados mesmo durante uma execução (nunca viram prompt
na fila) e o host recusa os que não podem rodar ali.

**Painel de login OAuth.** Quando um sign-in começa — por `l` ou por `/mcp login
<nome>`, com o gerenciador aberto ou não — abre um modal de entrada sobre a
lista (se o gerenciador estava fechado, ele fecha sozinho quando o sign-in
termina). Título ` Entrar em NOME `. Conteúdo, de cima para baixo:

1. instrução: `Aprove o acesso no navegador que acabou de abrir. Se ele não
   abriu, abra esta URL:` (ou só a segunda frase quando o navegador não pôde ser
   aberto);
2. a **URL de autorização completa**, em `link_accent`, quebrada por células (a
   URL não tem espaços), sem truncar silenciosamente: se não couber na altura
   disponível a última row termina em `…`; `Ctrl+Y` copia sempre a URL inteira
   e exata (a exibição é sanitizada, a cópia não);
3. `Navegador em outra máquina? Cole a URL para onde ele redirecionou:` e o
   campo de uma linha com caret, que mostra o final do texto quando excede a
   largura e aceita digitação, colagem e `Ctrl+V` (limite 4096 caracteres);
4. a linha de aviso (por exemplo, URL inválida ou erro ao entrar);
5. rodapé `Enter enviar · Ctrl+Y copiar URL · Esc cancelar`.

`Enter` com o campo preenchido entrega a URL ao sign-in em andamento (o mesmo
caminho de `/mcp login <nome> <url>`) e limpa o campo; o painel só fecha quando
o host informa o fim do sign-in (sucesso, falha, tempo de 5 minutos esgotado ou
cancelamento), que também notifica o resultado. `Esc` e `Ctrl+C` cancelam o
sign-in e fecham o painel. Mouse e paste ficam capturados pelo painel; a URL e o
texto colado nunca são interpretados como comando.

**Avisos.**

- Aviso de início: no máximo **um** por sessão, depois que as conexões em
  segundo plano assentam (ou 15 s após o início, sem listar quem ainda conecta),
  e só se houver algo a dizer. Forma: `MCP · falhou: a, b · requer login: c ·
  projeto sem confiança: d. Use /mcp` (grupos vazios são omitidos, no máximo
  cinco nomes por grupo e `+N`, nomes sanitizados). O estado "nunca confiar"
  não gera aviso. Config ilegível continua num aviso próprio (`mcp desativado:
  erro de configuração: …`).
- Avisos de ação (resultado de enable/disable/login/logout/trust/remove etc.):
  uma frase em português, com segredos redigidos, no toast ou, com o modal
  aberto, na linha de aviso (o resumo de testar/reconectar/desconectar é limitado
  a 160 caracteres).

**Degradação.** Terminal estreito: título truncado com `…`, alvo e ajuda quebram
por palavras, o modal nunca passa de largura menos duas células. Altura curta: a
lista rola por servidor mantendo o selecionado visível e o rodapé sempre
presente; abaixo de 12 rows só o servidor selecionado e o rodapé. Sem cor e com
reduced motion o conteúdo e o layout são idênticos.

**Testes.** Reducer (teclas, subcomandos com aspas, confirmações, painel de
login, seleção por nome entre snapshots), render com `TestBackend` (cada estado,
métricas, rodapé contextual, URL longa quebrada, caret, larguras 40/80, sem
cor) e worker real da TUI (enable/disable gravando no arquivo definidor, login
com a URL no painel e fim do sign-in, trust/untrust, aviso de início único).

### 15.8 Toasts

- máximo três visíveis;
- fila bounded em 100; ao exceder, descartar primeiro info expirável, nunca
  error não reconhecido;
- error não expira automaticamente enquanto não reconhecido;
- info/success expiram em 5_000 ms no `FrameClock` injetado
  (`Tick`/`StatusTick`/`SyncClock`);
- cada toast visível ocupa uma row truncada pela largura do scrollback;
- reduced motion desativa transições, não duração.
- `tool_limit` / `turn_limit`: mensagem humanizada via bloco `System` colapsado (não toast efêmero); `turn_limit` só existe quando um teto foi configurado e mostra `(N/N)` — turns são ilimitados por padrão; `tool_limit` com caps 0/0 explicitamente configurados usa mensagem dedicada, não 32/96; ActivityRail mostra `turn N/M · reads n/m · edits n/m` só a partir de 80% do limite, quando largura ≥ 72 (`reads`/`edits` deste turn); aviso one-shot ao atingir 80% dos turns do run e 80% do batch deste turn.

## 16. State machines

### 16.1 Assistant e Thinking streaming

```text
Absent
→ Streaming
→ Complete
  ├→ Failed
  └→ Cancelled
```

O reasoning usa a sequência explícita:

```text
Absent → ThinkingStarted → ThinkingDelta* → ThinkingEnded → Complete
                                                   ├→ Failed
                                                   └→ Cancelled
```

Regras:

- delta antes de start cria placeholder diagnosticado e pede snapshot;
- sequence repetida é ignorada;
- gap de sequence pede snapshot;
- end sempre substitui conteúdo parcial pelo snapshot final;
- end flusha coalescer.
- o normalizer mantém uma única autoridade `reasoning_open`; texto, tool ou
  stop fecham reasoning antes de publicar o novo domínio;
- `ThinkingEnded` completa o bloco corrente e entra em `AwaitingProvider`; o
  evento seguinte decide entre `Thinking`, `Responding`, tool ou terminal;
- evento tardio depois de outcome terminal pode completar somente a cauda já
  terminalizada; nunca reabre lifecycle nem ActivityRail.
- Resposta com lifecycle `Cancelled` mantém o cabeçalho `Slim · interrupted · partial`
  após expirar o toast. A atualização terminal alcança somente o último trecho
  do turno atual; a apresentação reflete esse estado no cabeçalho compartilhado,
  sem reclassificar blocos concluídos ou respostas de turnos anteriores.
  Esse rótulo deriva do estado da TUI aberta; não acrescenta metadados ao histórico
  durável nem afirma rollback de ferramentas.

### 16.2 Tool lifecycle

```text
Pending → Running → Complete
                  ├→ Failed
                  └→ CancelRequested → Cancelled|Complete|Failed
```

Cancel é request, não fato consumado. A UI só mostra `Cancelled` ao receber
evento final.

### 16.3 Input/approval lifecycle

```text
Absent → Pending → ResponsePending → Accepted
                              └────→ Rejected
```

`AnswerInput`, `Approve` e `Reject` não promovem o bloco: apenas registram que a
resposta aguarda ack e bloqueiam reenvio duplicado. Somente ack com o mesmo ID
termina o lifecycle. Ack stale/duplicado é no-op; request duplicado idêntico é
idempotente; conflito de payload pede snapshot. Outcome terminal da run não
apaga request pendente persistido. Replay dos mesmos eventos em `AppState` novo
reconstrói o mesmo pending/resultado sem emitir comandos.
Enquanto `ResponsePending`, teclas e paste não alteram o composer. Approval
captura `Y/N` diretamente e preserva qualquer draft preexistente; não aceita
edição textual até o ack. Assim texto digitado durante a espera nunca vira o
próximo prompt por acidente.

### 16.4 Focus

Prioridade:

```text
capturing overlay > inspector/drawer > Todo dock focado > composer > scrollback
```

Setas/PageUp/PageDown/Home/End chegam primeiro ao overlay/autocomplete
capturante; somente sem captura ativa viram intents do scrollback.

Ao fechar overlay, restaurar `restore_focus` se ainda existir; caso contrário,
composer.

### 16.5 Surface lifecycle

```text
Stopped → Entering → Active → Leaving → Stopped
                    └→ Failed → Restoring → Stopped
```

Na v1 existe somente `FullscreenBackend`; não há troca de surface nem comando
`/surface`. Uma futura surface não pode ser adicionada sem nova decisão de
produto e novo contrato de lifecycle.

## 17. Input e keybindings

### 17.1 Normalização

Input bruto é normalizado em:

```rust
pub enum InputEvent {
    Key(NormalizedKey),
    Paste(Arc<str>),
    Mouse(NormalizedMouse),
    FocusGained,
    FocusLost,
    Resize(Size),
}
```

Kitty/CSI-u é capability, não requisito. O mesmo `KeyAction` pode ter aliases
por terminal.

### 17.2 Keymap default

| Ação | Default |
|---|---|
| enviar | Enter |
| newline | Shift+Enter; Ctrl+Enter fallback |
| steer durante run | Alt+Enter |
| fechar/cancelar nível atual | Esc |
| abortar run | Ctrl+C quando run ativo e nenhum modal captura |
| sair | Ctrl+C quando idle e composer vazio; confirmação se necessário |
| help | F1 ou `?` via command palette |
| command palette | Ctrl+P |
| trocar Mode | Shift+Tab; `/mode` |
| model | Ctrl+L |
| expandir/recolher Todo dock | Ctrl+T |
| diff inspector | Ctrl+D |
| activity inspector | Ctrl+J |
| session tree | Ctrl+R |
| diagnostics | Ctrl+G |
| trocar de aba no painel Detalhes (Alterações, Atividade, Sessão, Diagnósticos) | ← / → com o painel aberto |
| search scrollback | Ctrl+F |
| filtrar busca (todos/erros/tools) | Tab com a busca aberta |
| copiar texto original do bloco selecionado/última resposta, sem quebras visuais | Ctrl+Y |
| desfazer/refazer edição do rascunho | Ctrl+Z / Ctrl+Shift+Z |
| navegar por palavra | Ctrl+← / Ctrl+→ |
| apagar palavra anterior/seguinte | Ctrl+Backspace / Ctrl+Delete |
| tentar novamente conexão pausada | /retry |
| salvar modelo/esforço atual como padrão global | /model --default |
| mover cursor | Left / Right |
| início/fim da linha | Home / End |
| apagar à frente | Delete |
| live edge | End |
| prompt anterior/seguinte | ↑ / ↓ com composer vazio no live edge |
| completar `` | `@` + Tab ou Enter |
| rodar comando do usuário (só Auto) | `!comando` |
| iniciar comando em segundo plano (só Auto) | `!& comando` |
| inspecionar/controlar jobs da sessão | `/jobs` |
| gerenciar servidores MCP (estados, login OAuth, confiança, ativar) | `/mcp` (§15.7.2) |
| retomar / renomear / voltar turno | /resume, /rename TÍTULO, /rewind |
| expand/collapse block | Enter sobre bloco focado |
| responder input pendente | digitar no composer e Enter |
| aprovar/rejeitar request | Y / N, sem modificadores |

Com a viewport pinned (posição de leitura explícita), `Home`/`End` navegam
para `Top`/live edge mesmo com draft preenchido — o draft é preservado e só
a viewport se move; no live edge com draft, continuam editando o cursor. É
isso que torna a promessa `End latest` do footer verdadeira com draft.

Atalhos são configuráveis por ação sem permitir conflito silencioso. Config
duplicada gera diagnóstico e mantém o primeiro binding válido.

O composer tem prioridade: `Enter` alterna o bloco focado somente com composer
vazio, sem overlay/autocomplete capturante e sem modificadores. Com draft,
`Enter` mantém a semântica de submit; `Shift+Enter`/`Ctrl+Enter` mantêm newline
e `Alt+Enter` mantém steer. Expansão ocorre inline no scrollback, sem modal nem
scroll aninhado.

Input pendente captura o submit do composer antes de prompt/slash/steer e não
envia a resposta ao provider. Approval pendente captura `Y/N` e bloqueia edição
do composer; `Ctrl+C` continua abortando a run. Enquanto `response_pending`,
todo input de composer e paste é ignorado até ack aceito ou rejeitado.

### 17.3 Esc cascade

1. fechar autocomplete;
2. fechar modal capturante;
3. fechar drawer/inspector;
4. recolher Todo dock expandido;
5. cancelar seleção/search;
6. cancelar a preparação OAuth do prompt, se houver;
7. pedir cancelamento de tool focada;
8. pedir abort do run;
9. não sair silenciosamente.

## 18. Mouse e hit testing

Mouse é opcional e desligável.

Suportar:

- wheel/trackpad scroll;
- click em block/tool/Todo dock/inspector/tab;
- drag de scrollbar (deferido após o Slice 4; a primeira entrega cobre somente
  visualização e wheel/teclado);
- seleção interna somente se não conflitar com seleção nativa;
- Shift como escape para seleção do emulador quando aplicável.

Revisão autorizada de 14/09/2026 — seleção textual: o início do arrasto usa
as regiões de conteúdo do último frame pintado. A seleção permanece na conversa
ou no interior do inspetor de origem, sem alcançar composer, rodapé, scrollbar,
bordas ou menus sobrepostos. Realce e cópia usam o mesmo intervalo de texto
visível, sem pintar o preenchimento vazio à direita; preservam indentação,
espaços internos e quebras entre linhas. Arrasto invertido e glyphs largos
devem selecionar unidades completas. Resize, scroll e mudança de conteúdo
invalidam a seleção por coordenadas, evitando copiar outra posição silenciosamente.
O clique direito copia o trecho selecionado; sem seleção, mantém o paste
existente. Um arrasto sem texto não cola nem cancela a execução. A seleção é
materializada antes da cópia mesmo quando drag e clique chegam no mesmo lote.
Após sucesso efetivo do clipboard, mostrar um único aviso discreto `Copiado`,
reutilizando o toast existente e sua expiração; falha nunca produz confirmação
de sucesso. Não é seleção de conteúdo fora da viewport nem nova integração
com a seleção nativa do emulador.

`LayoutPlan` produz `HitRegion { rect, target, z_index }`. Hit test percorre por
z-index. Nunca reconstruir layout dentro do handler de mouse.

Scroll events são acumulados por frame e limitados a metade da viewport para
evitar saltos extremos. No Slice 4, wheel, setas, PageUp/PageDown, Home e End
usam o mesmo `ScrollMetrics` puro medido antes do reducer; drag permanece fora
do escopo.

## 19. Markdown, ANSI e Unicode

### 19.1 Sanitização

Texto de modelo/tool é não confiável. Antes do parse:

- remover terminal control sequences não permitidas;
- permitir somente SGR/links quando o source é explicitamente ANSI-safe;
- impedir OSC clipboard/title vindos de conteúdo;
- limitar tamanho por bloco/materialização;
- preservar texto original para copy em store seguro;
- error body HTTP é lido em streaming até 4 KiB, nunca integralmente;
- credenciais em headers e query entram na mesma redaction antes de erro público;
- índices de tool são convertidos com bounds checked; required ausente falha fechado;
- stop tool-required sem call normalizada retorna erro, nunca completion.

### 19.2 Unicode

- cursor move por grapheme, não byte/char;
- wrap usa display width;
- prosa (pensamento, prompt do usuário) quebra na última palavra que cabe e
  descarta esse espaço; palavra maior que a row quebra entre graphemes.
  Output de tool e código mantêm quebra por grapheme;
- nunca dividir wide char no limite;
- combining mark acompanha base;
- tabs expandem com tab stop configurado;
- invalid UTF-8 recebido de processo vira replacement controlado no adapter,
  antes da TUI.

### 19.3 Highlight

- carregar syntax set sob demanda;
- cachear por language/content generation/theme;
- desconhecido usa plain code style;
- erro de highlighter volta plain, não quebra bloco;
- blocos colapsados não fazem highlight/wrap integral antes de expandir.

### 19.4 Code blocks e diffs

Code block comum usa `code_bg`, ligeiramente distinto do transcript. Uma rail
neutra e label dim separam o bloco da prosa:

```text
│ rust · src/auth/session.rs
│ let token = refresh.lock().await;
│ refresh_once(token).await?;
```

Não usar cantos decorativos nem box completo por padrão. `code_bg` e a rail
fornecem profundidade suficiente. A label contém somente linguagem e path curto.
Overflow horizontal usa viewport; nunca reflow de código.

Diff real é a única exceção com background. O renderer usa:

- background verde/vermelho quase preto em toda row adicionada/removida;
- background mais intenso somente no trecho intraline alterado;
- `+`/`-` e line number sempre presentes, para não depender só de cor;
- duas linhas de contexto antes e depois de cada hunk por padrão;
- gaps como `⋯ N linhas sem alteração`;
- `Enter` expande/recolhe hunk ou arquivo inline;
- o diff integral permanece disponível no Diff inspector.

Código inline sugerido pelo modelo que não corresponde a um diff conhecido não
recebe background de add/remove.

### 19.5 Prosa e headings

Prosa Markdown usa `text`; ênfase, listas e quote variam peso/estilo sem
colorir parágrafos inteiros. Code inline (`paths`, comandos) usa `text` sobre
um chip um degrau acima de `code_bg` (`code_bg` misturado 10% com `text`); em
ANSI16/no-color, onde o chip colapsa no preto, usa `tool_accent`. `code_rail` é só o trilho de blocos de código, ilegível como
texto sobre fundo near-black. Blocos fenceados usam `text`. Links usam
`link_accent`. Marcadores Markdown estruturais não aparecem no buffer: H1 usa
`heading_accent` em negrito sublinhado e H2–H6 usam `heading_accent` em
negrito, sem introduzir token novo. Markdown parcial durante streaming permanece legível e
converge para a projeção final. Medição e renderização consomem a mesma projeção
Markdown para que marker removal, Unicode e wrap não divirjam.

## 20. Imagens

M3 adiciona suporte capability-gated:

```rust
pub enum ImageProtocol { Kitty, ITerm2, Sixel, Placeholder }
```

Regras:

- detectar capability uma vez por surface enter;
- resize antes de encode;
- limitar bytes/dimensões;
- cachear imagem processada por hash + tamanho em células;
- deletar imagem terminal quando frame que a contém deixa de existir;
- inline backend pode usar placeholder mesmo quando fullscreen suporta imagem;
- alt text sempre existe;
- falha de protocolo mostra placeholder e diagnóstico.

Entrada de imagem na TUI:

- path digitado, clipboard e drag-and-drop que o terminal normalize como path
  produzem um attachment chip no composer;
- o runtime copia/deduplica a imagem por hash na sessão; a TUI guarda apenas
  `ImageId` e preview;
- modelo sem visão produz erro explícito no transcript, sem descartar o anexo;
- o chip pode ser removido antes do envio e sua remoção é uma ação reversível do
  composer.

Windows M1 não depende de imagem inline.

## 21. Themes e glyphs

### 21.1 Tokens semânticos

```rust
pub struct Theme {
    pub background: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub surface_elevated: Color,
    pub composer_bg: Color,
    pub user_prompt_bg: Color,
    pub text: Color,
    pub muted: Color,
    pub secondary_text: Color,
    pub accent: Color,
    pub heading_accent: Color,
    pub link_accent: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub border: Color,
    pub border_focus: Color,
    pub operational_divider: Color,
    pub progress_track: Color,
    pub progress_fill: Color,
    pub scrollbar_track: Color,
    pub scrollbar_thumb: Color,
    pub code_rail: Color,
    pub selection: Color,
    pub user_accent: Color,
    pub assistant_accent: Color,
    pub reasoning_accent: Color,
    pub tool_accent: Color,
    pub diff_add: Color,
    pub diff_remove: Color,
    pub diff_add_bg: Color,
    pub diff_remove_bg: Color,
    pub diff_add_emphasis_bg: Color,
    pub diff_remove_emphasis_bg: Color,
    pub code_bg: Color,
    pub backdrop: Color,
}
```

Componentes não referenciam cores literais.

### 21.2 Capabilities

- truecolor;
- 256 colors;
- 16 colors;
- no-color;
- Unicode glyphs;
- ASCII fallback;
- reduced motion.

Theme resolve para capabilities na entrada da surface. A cache guarda o theme
resolvido, não `auto`. Em 16 colors/no-color, níveis de surface podem colapsar;
bordas, labels, padding e glyphs preservam hierarquia sem depender do RGB.

### 21.3 Theme default aprovado

Paleta truecolor normativa:

| Token | Valor | Uso |
|---|---|---|
| `background` | `#000000` | fundo mais profundo do terminal |
| `surface` | `#000000` | transcript e região principal |
| `surface_alt` | `#181818` | rails, docks e regiões secundárias |
| `surface_elevated` | `#181818` | overlays e drawers |
| `composer_bg` | `#000000` | composer integrado ao transcript |
| `user_prompt_bg` | `#141414` | faixa elevada do usuário, largura total da conversa |
| `text` | `#E8E5DB` | texto principal marfim |
| `muted` | `#99978E` | metadata, pendente e hints legíveis |
| `secondary_text` | `#BCB9AF` | labels, counters e paste token |
| `accent` | `#8AADD4` | navegação e controles; verde reservado à identidade e sucesso |
| `heading_accent` | `#E8E5DB` | headings; hierarquia por peso, não por cor |
| `link_accent` | `#8AADD4` | links e targets navegáveis |
| `border` | `#3A3A3A` | separadores e boxes funcionais |
| `border_focus` | `#8AADD4` | composer/drawer focado |
| `operational_divider` | `#3A3A3A` | rails operacionais |
| `progress_track` | `#262D35` | trilho de progresso |
| `progress_fill` | `#78D99B` | progresso conhecido e saudável |
| `scrollbar_track` | `#24231A` | trilho quase invisível da scrollbar |
| `scrollbar_thumb` | `#626756` | posição da viewport |
| `user_accent` | `#BCB9AF` | label/rail do usuário |
| `assistant_accent` | `#72CC91` | label Slim e cursor de streaming |
| `reasoning_accent` | `#A99FD6` | linhas de pensamento (marcador, rótulo, corpo em itálico) e modo Plan |
| `tool_accent` | `#BCB9AF` | tools e activity estrutural |
| `success` | `#72CC91` | conclusão/healthy |
| `warning` | `#E7C15A` | atenção e limites próximos |
| `error` | `#E87973` | falha/cancelamento relevante |
| `code_rail` | `#68665A` | rail de code/output expandido |
| `selection` | `#303842` | seleção/foco textual |
| `diff_add` | `#72CC91` | `+` e metadata de adição |
| `diff_remove` | `#E87973` | `-` e metadata de remoção |
| `diff_add_bg` | `#172A1E` | row adicionada |
| `diff_remove_bg` | `#2A1816` | row removida |
| `diff_add_emphasis_bg` | `#225734` | trecho intraline adicionado |
| `diff_remove_emphasis_bg` | `#512A25` | trecho intraline removido |
| `code_bg` | `#141414` | code em bloco e inline, separado do transcript |
| `backdrop` | `#4A4A4A` | foreground de tudo atrás de um modal centralizado |

Componentes não podem inferir semântica a partir do RGB resolvido; usam tokens.

### 21.4 Bordas, densidade e glyphs

- sem borda externa da aplicação;
- boxes são funcionais: composer, overlays e drawers; não envolver cada mensagem;
- profundidade vem de surfaces near-black e borders, não de sombras simuladas;
- user prompt usa o marcador `●` ao lado do texto, sobre `user_prompt_bg`, em
  largura total; o agente mantém um único cabeçalho `● Slim ─────` por turno,
  no mesmo canal, com todo texto na coluna 4;
- SessionRail tem uma row; a atividade é a última row da OperationalBar, que tem
  uma a três rows;
  SessionRail é conversacional e adaptativa, nunca aparece no welcome/emergência;
- composer tem uma a cinco rows de conteúdo conforme draft/altura e uma row no
  modo de emergência;
- rails verticais não aparecem em user/assistant; tool/code expandidos usam
  indentação de quatro células;
- output textual de tool expandida usa `secondary_text`; resumo concluído usa
  `muted`. Não há mudança de paginação, retenção ou quantidade de linhas;
  O diff aplicado expandido usa a classificação dos hunks para colorir e
  preencher o fundo de adições/remoções, preservando `+`/`-`, indentação,
  wrap e texto copiado; a indentação externa permanece neutra.
  No TODO expandido, o resumo usa texto secundário fora de foco; a tarefa
  selecionada recebe fundo neutro. Expansão manual e alturas são preservadas.
- uma row vazia depois do user band; thinking e tools são adjacentes; o
  cabeçalho `● Slim` fica direto sob essa row e abre o turno; uma row separa
  prosa do assistente de tools/thinking nos dois sentidos; exatamente uma row
  antes de cada novo user após o primeiro;
- thinking colapsado e tool rows colapsados têm uma row cada;
- números dinâmicos usam largura/tabulação estável para não deslocar layout;
- glyphs normativos: `✓` tool complete, `○` running/pending no transcript,
  spinner braille no único indicador animado (Thinking visível, a única
  chamada viva visível ou ActivityRail; `| / - \` sem cor), `✕` failed,
  `▸`/`▾` para pensamento recolhido/expandido (fallback `>`/`v`),
  `>` composer (sempre ASCII: `›` é Ambiguous no Windows, G264);
- fallback ASCII: `+`, `~`, `o`, `x`, `>` respectivamente;
- no-color mantém significado por glyph, label e texto de status, e continua
  animando: `NO_COLOR` retira matiz, não movimento;
- reduced motion congela spinner, remove caret e mantém status textual e os
  relógios de segundos;
- o rail de turno concluído recua para tom ultra-discreto (`rail_settled`, `#222222`
  aprox.) e é omitido na linha vazia de respiro após o prompt do usuário; o rail
  vivo pulsa suavemente em sincronia com o spinner;
- no modo ativo (20 fps / 50 ms), rótulos vivos (`Pensando`, ferramenta única em
  execução e fase do rodapé) recebem shimmer cossenoidal suave (`shimmer_color`)
  com pausa de respiro entre ciclos; spinner e caret respiram por senoide;
  `reduced_motion` e `ColorDepth::None`/`Ansi16` suprimem o shimmer mantendo
  legibilidade estática e sem reflow;
- foco nos sheets recebe uma faísca suave na seta `→` (`focus_accent`, 166 ms) e
  a hairline superior de sheets recém-abertos assenta de `accent` para `border`
  em 200 ms; reduced motion exibe os tons estáveis;
- motion nunca altera largura, alinhamento ou posição de texto.

O default é near-black estratificado com profundidade contida. Themes
alternativos podem mudar tokens, nunca remover hierarquia entre surfaces,
agregação de tools ou prioridades responsivas.

## 22. FullscreenBackend

### 22.1 Entrada

Ordem normativa:

1. capturar estado anterior;
2. ativar UTF-8/VT no Windows;
3. ativar raw mode;
4. entrar alternate screen;
5. ativar bracketed paste;
6. ativar focus events/mouse se configurados;
7. esconder cursor até o primeiro frame focável;
8. instalar guard de restore;
9. executar primeiro draw.

Se um passo falha, reverter os anteriores na ordem inversa.

### 22.2 Draw

- obter size atual;
- construir `LayoutPlan`;
- renderizar para buffer Ratatui;
- posicionar cursor do composer;
- `Terminal::flush()` envia diff;
- o frame é delimitado por synchronized output (DEC 2026,
  `CSI ?2026h`/`CSI ?2026l`), fechado mesmo se o draw falhar; a restauração do
  terminal também o fecha. Terminais sem o modo ignoram os marcadores;
  `SLIM_SYNC_OUTPUT=0` desliga;
- commit de revisions somente após write bem-sucedido.

### 22.3 Saída

Ordem inversa, idempotente:

1. mostrar cursor;
2. desativar mouse/focus/paste;
3. sair alternate screen;
4. desativar raw mode;
5. restaurar console flags;
6. flush final.

Drop pode tentar restore, mas shutdown explícito é o caminho principal.

## 23. InlineBackend (histórico; não planejado)

Este capítulo descreve uma possibilidade histórica do design. M4/inline não
pertence ao produto atual, não entra em M0–M3 e não pode ser usado como base para
criar um backend fullscreen.

Modelo:

- blocos completos e imutáveis podem ser committed ao scrollback nativo;
- região viva contém streaming, composer, operational bar e overlays
  compatíveis; não reintroduz header no topo;
- backend mantém anchor e número de linhas da região viva;
- renderiza offscreen para Buffer;
- converte região para ANSI;
- escreve somente diff da região viva;
- resize invalida região e faz redraw controlado;
- troca de backend nunca reaproveita cursor bookkeeping do outro backend.

Overlays que exigem screen coordinates podem degradar para selector inline.
Cada overlay declara fallback obrigatório.

## 24. Falhas e recuperação

### 24.1 Render fault por bloco

Se um renderer de bloco falha:

- capturar tipo do bloco e error class;
- registrar métrica sem conteúdo sensível;
- renderizar bloco fallback limitado;
- contar falhas consecutivas;
- desabilitar custom renderer após limite;
- manter restante do frame.

### 24.2 Falha global de frame

- não commit revisions;
- preservar último frame válido;
- invalidar caches envolvidos;
- tentar um full redraw sem feature opcional;
- se repetir, restaurar terminal e encerrar com stderr claro.

### 24.3 Falha de effect

- manter draft/estado autoritativo;
- publicar `EffectFailed`;
- mostrar error block/toast conforme severidade;
- falha terminal do provider usa `RunFailed` e permanece em um error block após
  expirar o toast; a sessão salva inclui a razão com segredos removidos mesmo após ferramentas;
- ao esgotar a recuperação, preservar a causa e informar as recuperações realizadas;
  a falha de uma execução inclui orientação persistente para retomar na mesma
  conversa após resolver a causa ou aguardar o prazo informado;
- oferecer retry somente quando operação for idempotente.

Política de recuperação do provider (revisada em 20/09/2026):

- até duas recuperações consecutivas por requisição; sucesso reinicia esse contador,
  sem reiniciar `max_turns`; desde 27/09/2026 cada retry reenvia o turno atual e não
  consome `max_turns`;
- o teto global de seis recuperações (e a espera acumulada de `Retry-After`) vale por
  episódio: reinicia depois de um lote de ferramentas que o governor classifica como
  progresso (`WorkspaceChanged`, `ValidationGreen`, `NewEvidence`,
  `DiagnosticsChanged`, `ExternalInput`). Falha distinta, dependência alterada,
  resposta vazia, retry, texto parcial e evidência repetida não contam; sem progresso o
  sétimo esgotamento continua terminal (29/09/2026);
- resposta normalmente encerrada sem texto útil nem ferramentas admite uma
  recuperação por requisição, contando no teto global; vazio repetido é falha explícita;
- preservar efeitos já executados e não reenviar uma requisição que já emitiu ferramentas;
- espera automática acumulada limitada a 60 s; nunca reduzir `Retry-After` para
  caber no orçamento: prazo maior encerra com a espera requerida e trabalho pendente;
- códigos estruturados desconhecidos em 502/503/504 admitem recuperação limitada,
  salvo indicação explícita de erro permanente; 429 desconhecido continua terminal,
  assim como autenticação e cota/gasto esgotados.

### 24.4 Gap de eventos

- detectar sequence gap;
- marcar entidade `desynced`;
- pedir `SessionSnapshot`;
- continuar mostrando último estado conhecido com indicador;
- snapshot substitui estado derivado;
- nunca inventar completion.

### 24.5 Panic/signal

Panic hook não escreve UI complexa. Ele:

1. aciona restore idempotente;
2. escreve resumo em stderr;
3. preserva crash artifact conforme policy do harness.

Signals usam o mesmo shutdown path; não duplicar sequência terminal.

### 24.6 Preparação do prompt e recuperação após cancelamento

Cada prompt enviado passa por uma admissão identificada antes da preparação
OAuth. Cancelamento ou falha antes do início da run resolve seu `in_flight`
uma única vez: um prompt `Direct` volta ao composer quando ele está livre; se
o usuário já começou outro draft, o prompt cancelado vai para a fila pausada.
Um prompt `Queued` volta ao início da fila pausada. A origem e a identidade,
não o conteúdo textual, distinguem prompts repetidos. IDs e geração são
efêmeros e não são gravados no journal.

O snapshot `prompt_queue.v1` pode conter o campo opcional
`recovery_draft` (`#[serde(default, skip_serializing_if = "Option::is_none")]`),
que registra somente o prompt `Direct` restaurado no composer;
não é uma segunda entrada executável na fila. Snapshots antigos sem o campo
continuam legíveis. Após restart, o texto volta ao composer se estiver vazio;
se houver um draft novo, o prompt recuperado é transferido uma vez para a fila
pausada. Ressubmissão, transferência, edição ou descarte explícito consomem a
recuperação correspondente; drafts gerais não são persistidos a cada tecla.

Ao encerrar durante uma preparação, a UI reconhece `Shutdown` sem aguardar o
cleanup OAuth. O owner supervisionado drena o trabalho pendente até o limite
de 35 s. O resultado do cleanup retorna pelo worker/`finish`; `run_tui` imprime
avisos em stderr somente depois de restaurar o terminal. `UiEvent::Shutdown` é
somente o sinal de encerramento, não o canal para avisos finais.

Depois que o POST de refresh foi enviado, Esc encerra imediatamente a espera
da TUI; o owner OAuth continua a reconciliação e persiste a credencial
sucessora. A conclusão tardia nunca inicia o prompt cancelado. A próxima
admissão consulta a sucessora persistida e a usa para autenticar a chamada. Se
a persistência falhar ou não puder ser confirmada, o cleanup retorna o aviso
de efeitos incertos e `run_tui` o imprime em stderr depois de restaurar o
terminal.

## 25. Windows-only

M1 deve provar no Windows:

- Console UTF-8;
- VT input/output;
- raw mode restore;
- Shift+Tab e modificadores;
- bracketed paste;
- resize durante streaming;
- Ctrl+C/Esc;
- cursor/IME no composer;
- terminal close/crash;
- stdout síncrono sem falso backpressure;
- Windows Terminal e pelo menos um terminal alternativo documentado.

Não assumir que `stdout.write(false)` significa bytes pendentes em console
síncrono. O adapter verifica buffer real antes de entrar em estado de
backpressure.

## 26. Observabilidade

Sem capturar prompt/output por default.

Métricas:

- input-to-frame latency;
- render duration por estágio;
- frames requested/rendered/coalesced/dropped;
- cache hit/miss/eviction por cache;
- visible blocks/rows;
- event lane occupancy/high-water;
- core→projector occupancy/high-water e capacidade de payload retida na fila,
  separados do ledger append-only do core;
- snapshot resync count;
- render faults;
- terminal restore attempts/failures;
- bytes written por frame;
- full redraw reasons;
- RSS opcional no benchmark, fora do hot path.

Trace de frame usa correlation ID, surface kind e revisions, nunca conteúdo.

## 27. Budgets de desempenho

Budgets iniciais, medidos em release numa máquina Windows de referência:

| Métrica | Budget |
|---|---:|
| input→frame p95, cache warm | `≤16 ms` |
| janela máxima de streaming | `16 ms` |
| motion ativo | `20 fps` nominais (`50 ms`); degrada primeiro sob backpressure; 0 wakeups ocioso |
| welcome-only | `0` redraws periódicos; redesenha somente por evento/resize |
| primeiro delta | frame imediato |
| resize/full redraw p95, 3k blocos/5 MiB | `≤50 ms` |
| idle sem run/stream animado | `0` ticks; reduced motion: `0` ticks de animação, com StatusTick semântico `1 Hz` somente para elapsed visível da ActivityRail |
| control event loss | `0` |
| lifecycle event loss | `0` |
| core→projector queue | capacity/high-water `1.024`; payload retido na fila `≤ capacity × maior delta aceito no corpus` |
| TUI control/data queue | `256` / `1.024`, bounded em todos os caminhos |
| restore em fault tests | `100%` |

Se um budget não for atingido:

1. salvar benchmark com commit/máquina;
2. identificar estágio pelo trace;
3. corrigir gargalo medido;
4. não aumentar budget sem decisão registrada.

## 28. Testes

### 28.1 Unit

- reducer por Action;
- focus cascade;
- scroll transitions;
- block lifecycle;
- tool cancellation;
- overlay stack;
- breakpoints;
- cache keys/invalidation;
- Unicode width/graphemes;
- keymap conflicts;
- error fallback.

### 28.2 Property

Gerar sequências de Actions e garantir:

- focus sempre aponta para target existente;
- overlay stack e z-order não divergem;
- anchor pinned resolve dentro da altura medida do bloco;
- viewport pinned não ultrapassa `total_rows - viewport_rows`;
- End retorna ao live edge;
- terminal size pequeno não causa panic;
- sequence gaps nunca produzem completion;
- reducer não perde draft após effect failure;
- cache eviction não muda output.

### 28.3 Golden buffers

Cobrir page-fill curto após histórico longo, troca para cauda após overflow,
anchor pinned estável sob append, Home/End, separador físico entre turnos e
scrollbar somente com overflow.

Matriz:

- widths 40, 80, 99, 100, 139, 140, 200;
- heights 8, 12, 24, 40;
- light/dark/no-color;
- Unicode/ASCII;
- collapsed/expanded;
- pending/streaming/complete/failed/cancelled;
- overlay/drawer;
- search selection;
- long lines/CJK/emoji/combining.
- mensagens longas usando toda a largura útil e continuação alinhada ao texto;
- H1/H2/H3 sem marcadores visuais, em negrito, com sublinhado só no H1;
- listas, ênfase, quote, code inline, links e Markdown parcial de streaming;
- tools agregadas por nome, expansão completa e exception rows de falha;
- composer boxed com uma row editável, draft multiline e paste atômico em várias larguras;
- Todo compacto/expandido junto da operational bar inferior;
- diff com contexto dobrado, row tint, intraline emphasis e no-color fallback;
- cinco níveis de surface distinguíveis sem depender somente de cor;
- user prompt elevado, assistant sobre surface e code em `code_bg`;
- composer boxed normal e composer compacto em baixa altura;
- ActivityRail/OperationalBar em estados wide/compact/hidden; SessionRail em limiares `79/80` e `11/12`;
- snapshots de spinner, streaming caret e progress rail em clocks determinísticos;
- reduced motion sem diferenças de layout ou conteúdo;
- scrollbar em live edge, pinned, hover/focus e no-color;
- SessionRail somente com transcript em `≥80×12`, ausente no welcome/emergência,
  sem duplicar contexto no footer e com cwd Unicode/UNC truncada por células.

Revisão visual manual: `cargo test -p slim-tui --test visual_snapshots --
--ignored` renderiza cenas canônicas pelo renderer de produção e grava uma
página HTML colorida por cena em `target/tui-snapshots/` (ou `SLIM_SNAPSHOT_DIR`).
Serve para comparar níveis de cinza, surfaces e pesos, que buffers de texto não
mostram; não substitui os goldens nem valida terminal físico.

### 28.4 PTY E2E

M1 Windows tem um gate ConPTY offline, mantido `#[ignore]` enquanto hosts sem
console real puderem abrir ConPTY sem produzir bytes. O comando explícito é
`cargo test -p slim-cli --test tui_pty -- --ignored --nocapture`.

- o executável vem primeiro de `SLIM_E2E_EXE`; sem override, usa
  `CARGO_BIN_EXE_slim`. Falhas citam caminho canônico, tamanho e SHA-256;
- a matriz obrigatória é `120×30`, `80×24`, `60×16`, `40×10` e
  `32×10`, incluindo reduced motion e `NO_COLOR` onde observáveis;
- cada caso usa provider HTTP loopback no mesmo processo e chave-sentinela,
  sem rede externa, segredo real ou provider comercial. A fixture emite
  reasoning→duas tools homônimas com IDs/outputs distintos→reasoning→answer;
- o driver espera marcadores observáveis com deadlines finitos, digita e envia
  o prompt, navega a seleção e usa Enter para expandir detalhe. Sleeps não são
  oráculo de sucesso;
- enter/leave do alternate screen, ordem causal, identidade das calls, detalhe
  expandido e restauração limpa são invariantes. Watchdog mata e coleta o
  filho em toda falha;
- cada execução persiste VT cru sanitizado e stream textual normalizado/diff em
  `analysis_outputs/streaming-thinking-tools-tui/conpty/`; chave-sentinela,
  auth temporário e caminho do workspace nunca podem aparecer nos artefatos;
- paste longo atômico, abort, crash restore, resize dinâmico e cursor position
  continuam gates PTY complementares, não substituídos pela matriz offline.

M4 Unix (referência histórica, não planejado):

- signals/suspend-resume;
- inline scrollback;
- Kitty keyboard;
- tmux/SSH matrix quando disponível.

### 28.5 Fault injection

- renderer panic/error;
- terminal write partial/failure;
- channel full;
- effect timeout;
- snapshot gap;
- malformed ANSI;
- image decode failure;
- clipboard unavailable;
- restore step failure.

## 29. Benchmarks

### 29.1 Corpus long-session

- 3.000–3.200 blocos;
- aproximadamente 5 MiB de conteúdo;
- Markdown, code fences, diffs, tools, thinking e errors;
- mistura de collapsed/expanded;
- Unicode realista.

### 29.2 Cenários

- first paint cold;
- steady-state sem mudança;
- append de delta;
- scroll contínuo;
- jump para live edge;
- expand/collapse;
- open/close drawer;
- overlay composition;
- resize 80↔200;
- theme switch;
- search highlight;
- stdout backpressure;
- cache eviction;
- fullscreen steady-state; inline permanece fora dos gates v1.

### 29.3 Metodologia

- separar setup/parse de steady-state;
- aquecer caches quando o cenário mede hot path;
- medir cold path separadamente;
- registrar allocations e bytes escritos;
- fixar corpus e seed;
- publicar máquina, OS, terminal, profile e commit;
- comparar p50/p95, não só média.

### 29.4 Medições manuais de streaming

Dois testes ignorados por padrão em `crates/slim-tui/tests/thinking_performance.rs`
cobrem o que o corpus long-session não cobre, que é uma única mensagem grande
em streaming. Rode em release:

```powershell
cargo test --release -p slim-tui --test thinking_performance -- --ignored --nocapture streaming_
```

`streaming_delta_cost_by_size` mede o custo de aplicar um delta e desenhar o
quadro em ~2 KB, 20 KB, 100 KB e 400 KB de texto acumulado, para a resposta e
para o resumo do pensamento. `streaming_output_bytes_per_frame` mede os bytes
que o terminal recebe por quadro, com prosa de linhas distintas: linhas
repetidas ou quase iguais fazem a rolagem parecer gratuita, porque o diff vê
poucas células diferentes. Os resultados de uma execução ficam em
`release/README.md`, não aqui.

## 30. Milestones normativos

Cada milestone recebe seu próprio plano de implementação, execução e gate. A
TUI v1 cobre M0–M3. M4 não é planejado; M5 só pode tratar hardening interno,
sem criar extensibility/plugin system.

### M0 — contratos e testkit

> **Checkpoint atual — quase completo.** Reducer é a única rota de mutação no
> binário (`Action → reduce → Effect`), com EffectRunner mínimo executando
> `Send`; `RevisionSet` tem os 6 campos normativos; IDs de bloco são
> monotônicos; Tool* chegam tipados; proptest cobre scroll/draft/layout. Faltam
> `SurfaceBackend` trait compartilhada, sequences por stream e as variantes
> Plan/Compaction/Custom do block model.

Entregas:

- tipos públicos;
- AppState/Action/Effect;
- reducer;
- ViewModel;
- Block model;
- SurfaceBackend trait;
- MemorySurface fake;
- clocks e IDs determinísticos;
- unit/property tests.

Não inclui terminal real.

Gate: uma sessão fake inteira materializa frames determinísticos sem I/O.

### M1 — fullscreen Windows

> **Checkpoint atual — fatia ampla; gate físico pendente.** Paleta §21.3 aplicada
> com superfícies pintadas (background/surface/surface_alt/composer_bg/
> user_prompt_bg), SessionRail adaptativa sem a antiga ContextRail fixa,
> ActivityRail de uma row, composer
> boxed de três rows com label `model (effort) · mode` e borda neutra, scrollback
> navegável via offset pin/live-edge/unseen, layout de emergência, mouse
> capability-gated, UTF-8/VT console flags com restore exato e cursor por largura
> de células da linha sanitizada. Golden matrix roda sobre TestBackend nas
> larguras/alturas normativas.
> Pendente: PTY/ConPTY E2E físico (teste escrito e `#[ignore]`) e validação
> manual Windows Terminal + alternativo da matriz §25.

Entregas:

- TerminalGuard;
- FullscreenBackend;
- scrollback, ActivityRail, composer boxed e operational bar;
- user/assistant/system/error blocks;
- input Windows;
- resize;
- theme near-black estratificado e motion básico;
- golden + PTY Windows.

Não inclui tools reais, mouse, imagens ou drawer.

Gate: abrir, conversar com provider fake, provar hierarquia visual de
scrollback/ActivityRail/composer/operational bar em truecolor e fallback,
resize e sair sem corromper terminal.

### M2 — integração com harness e performance

> **Checkpoint atual — integração central + pipeline essencial entreges.** Lanes
> bounded control 256 / data 1024 com fairness 32 drenando control primeiro;
> coalescer de deltas participando do runtime real; tool blocks tipados com
> agregação por nome/turno e exception rows para falha/cancelamento;
> `HeightIndex` prefix sums com locate O(log n), WrapCache bounded com identidade
> de instância/generation e inserts pós-scan, e render virtualizado; bench misto
> de ~5 MiB desenha o pipeline Ratatui steady-state via TestBackend, usa
> nearest-rank p95 e impõe o budget §27 como exit code. Todo dock já recebe
> eventos reais. Pendentes: ParseCache/LayoutCache dedicados e métricas §26
> exportadas.

Entregas:

- UiEvent/UiCommand reais;
- streaming/coalescing;
- tool blocks/progress/cancel;
- Todo dock fixo compacto/expandido;
- scroll pin/live edge;
- Wrap/height cache bounded; Parse/Layout caches permanecem futuros;
- virtualização/HeightIndex;
- métricas locais e long-session bench.

Gate: budgets M2 atingidos ou blocker documentado com trace reproduzível; os
goldens também provam `UiEvent`/`UiCommand` para queue, compaction, tool,
cancelamento e Todo dock.

### M3 — experiência completa fullscreen

> **Checkpoint atual — fatia ampla; gate final pendente.** Theme semântico,
> superfícies estratificadas, overlays, command palette, Markdown sanitizado,
> motion elapsed-time, ActivityRail por fase, caret streaming estável, welcome
> estática e orientada a estado/ação, reduced motion, usage/contexto vivos e
> fault isolation, picker responsivo, code/diff semântico, composer adaptativo,
> inspectors, busca, clipboard e anexos locais estão integrados.
> Permanecem para os próximos slices: fluxos Plan/Goal completos, métricas
> exportadas, resync por snapshot e o gate físico. M3 ainda não está concluído.

Entregas:

- inspectors adaptativos diff/activity/tree/diagnostics;
- overlays/modals;
- command palette;
- themes completos com surfaces estratificadas;
- motion system, progress rail, spinner e streaming caret;
- mouse;
- reduced motion/glyph fallback;
- clipboard/search;
- imagens capability-gated.

Gate: matriz golden completa e fault injection sem terminal leak, incluindo:

- `Auto → Read-only → Plan → Auto` por `Shift+Tab`;
- Plan awaiting approval e transição confirmada para Auto;
- Goal active/paused/blocked/verified/unverified;
- queued user blocks em FIFO de oito itens;
- atividade de tools, MCP e subagentes em bloco expansível;
- reasoning recolhido, clipboard/path image attachment e erro de modelo sem
  visão.

### M4 — não planejado

Inline, Unix PTY, tmux e parity entre surfaces não fazem parte do produto atual.

### M5 — hardening interno opcional

Entregas:

- CustomBlock schema somente se exigido pelo próprio core;
- renderer registry interno;
- widgets limitados;
- API stability policy;
- benchmark regression gate;
- documentação interna de manutenção; não criar marketplace, ABI ou plugin host.

Gate: custom renderer não pode quebrar loop, terminal lifecycle ou outros
blocos.

## 33. Definição de pronto final

> **Checkpoint atual: parcialmente atendida.** Fluxo normativo, fundação visual
> estratificada, scroll virtualizado, tool blocks tipados, lanes bounded,
> markdown com code/diff, palette/picker, motion semântico, composer adaptativo,
> inspectors/search/clipboard/anexos, proptest/fault/golden e benchmark com gate
> estão entregues e verdes. Permanecem pendentes: gate físico Windows
> (PTY/console real), Todo/Plan/Goal end-to-end pelo harness, métricas exportadas
> e resync por snapshot.

O design da TUI v1 está implementado quando:

- fullscreen Windows restaura terminal em todos os exits testados;
- streaming, tools e scroll não violam budgets;
- hierarquia visual entre background/surfaces/composer/overlays permanece
  legível em truecolor, 256, 16 e no-color;
- ActivityRail e composer boxed degradam sem perder informação; SessionRail adaptativa implementa o contrato conversacional do Slice 5;
- Todo dock permanece acima do composer em todos os tamanhos testados;
- drawers/overlays dos demais inspectors funcionam em todos os breakpoints;
- Markdown/Unicode/ANSI não quebram width/cursor;
- event gaps recuperam por snapshot;
- caches são bounded e semanticamente transparentes;
- custom blocks falham isolados;
- long-session benchmarks têm gate versionado;
- nenhuma feature de domínio tornou a TUI sua autoridade;
- documentação pública explica shortcuts, surface fullscreen, hierarchy visual,
  motion/reduced motion, themes e capabilities opcionais.

## 34. Referências de inspiração

- [Grok Build: dependências de rendering](https://github.com/xai-org/grok-build/blob/d92c5b0b8582fda358de1f97446aa74af44a464f/crates/codegen/xai-grok-pager/Cargo.toml#L845-L883)
- [Grok Build: pipeline e caches de render](https://github.com/xai-org/grok-build/blob/d92c5b0b8582fda358de1f97446aa74af44a464f/crates/codegen/xai-grok-pager/benches/bench.md#L209-L223)
- [Grok Build: crate principal da TUI](https://github.com/xai-org/grok-build/blob/d92c5b0b8582fda358de1f97446aa74af44a464f/crates/codegen/xai-grok-pager/src/lib.rs)
- [Ratatui](https://github.com/ratatui/ratatui)
- [Crossterm](https://github.com/crossterm-rs/crossterm)
- [termcn](https://github.com/shadcn-labs/termcn) — referência principal de componentes; port seletivo, sem dependência direta
- [OpenTUI](https://github.com/anomalyco/opentui) — referência de primitives/keymaps; runtime não adotado
- [Tokscale](https://github.com/junhoyeo/tokscale) — referência operacional baseada em Ratatui
- [Critique](https://github.com/remorses/critique) — referência para diff responsivo e fuzzy picker
- [tachyonfx](https://github.com/junkdog/tachyonfx) — candidato opcional para transições compostas
- [ratatui-image](https://github.com/benjajaja/ratatui-image) — candidato M3 para imagens capability-gated

Estas referências orientam mecanismos e fronteiras. A implementação do Slim
deve permanecer Rust/Ratatui, source-owned, menor que as referências e guiada
por seus próprios benchmarks. Nenhuma delas autoriza segundo runtime visual ou
novo proprietário do terminal.
