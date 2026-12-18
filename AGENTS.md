# AGENTS.md: Slim

Harness de coding agent em Rust (`crates/slim-core`, `crates/slim-cli`, `crates/slim-tui`, `crates/slim-lsp`). Este arquivo é a política operacional do repositório; `docs/history/RULES-legacy.md` preserva apenas o histórico de incidentes.

## Escopo, evidência e segurança

- Leia o fluxo afetado antes de editar ou afirmar fatos; trate docs datados, screenshots antigos e binários instalados como histórico até revalidar.
- Mantenha a solução simples e restrita ao escopo pedido; aponte problemas fora do escopo sem alterá-los.
- Confira `git status`/`git diff` antes de editar e preserve trabalho alheio. Sem commit, push, `reset --hard`, `git clean` ou alterações em funções de segurança/sandbox/restrição sem autorização explícita.
- Nunca use `sleep` ou polling bloqueante acima de 30s; operações longas rodam em background.

## Testes, build e lint

- **Mudança só documental:** não rode testes.
- **Mudança de código:** rode SOMENTE os testes diretamente referentes à alteração (`cargo test -p <crate> --lib <módulo/teste>` ou `cargo test -p <crate> --test <arquivo> <filtro>`, localizado via `rg -l '<símbolo>' crates tests`). Nunca rode suítes de outros módulos/provedores ou `cargo check --tests` amplo sem pedido explícito. Adicione teste de regressão focado para bugs corrigidos e comportamento novo.
- **Gates pesados só sob pedido explícito:** suíte completa do crate/módulo amplo, `cargo test --workspace`, `cargo check --tests` em múltiplos crates, `./refresh-slim.sh --test`, `e2e_v1`, `e2e_offline`, `smoke_workspace`, `real_*` e `--ignored` (exceto `visual_snapshots` em mudanças visuais).
- Mantenha um único processo Cargo por vez neste checkout e preserve `target/`.

## Verificação visual da TUI

- `docs/DESIGN-SLIM-TUI.md` §§2-29 é o contrato normativo da TUI (layout, motion, degradação e paleta). Alterações de contrato passam pela spec primeiro.
- Após mudanças visuais ou de layout na TUI, gere snapshots com `cargo test -p slim-tui --test visual_snapshots -- --ignored --test-threads 1` e inspecione diretamente os PNGs renderizados antes de concluir.

## Deploy local e gotchas de ambiente

- **Identidade do binário estático:** `~/.local/bin/slim` no macOS (`%USERPROFILE%\bin\Slim.exe` no Windows) é uma cópia estática que não acompanha o checkout automaticamente. Toda alteração de código do Slim termina publicando o binário com `./refresh-slim.sh` (sem `--test` se os checks focados passaram; `--keep` preserva `target/`, `--fast` compila sem LTO). Confirme depois que `which slim`, `slim --version` e a data de modificação batem com o build gerado. Nunca sobrescreva um binário arm64 em uso no lugar (`refresh-slim.sh` usa `install` + `mv` para evitar `Killed: 9`).
- **Toolchain Rust (`RUSTC`/`CARGO`):** mantenha `rustc`, `rustdoc` e `cargo` no mesmo toolchain. Se variáveis herdadas `RUSTC`/`CARGO` apontarem para uma instalação antiga/inválida, ajuste ou remova somente no processo da tarefa para evitar erro `E0514` e cache misto em `target/`.

## Documentação e handoffs

- `README.md` é a visão geral; `docs/README.md` indexa os docs ativos; `release/README.md` registra o deploy vigente; `tests/` contém integração entre crates registrada em `crates/slim-cli/Cargo.toml`.
- `CHANGELOG.md`, `docs/history/`, `release/history/` e `analysis_outputs/` são históricos. Ao mover docs, atualize os índices e valide links relativos.
- Ao mudar de fase ou encerrar uma etapa de trabalho longo, grave um `HANDOFF.md` conciso (objetivo, estado atual, checks executados, próximo passo e caminhos exatos) e siga em uma nova sessão ou fork em vez de compactar contexto no meio da tarefa.

## Estilo de comunicação (ASD-STE100)

Escreva todas as respostas ao usuário em aproximadamente 80% do tom ASD-STE100 (Inglês Técnico Simplificado).

- Frases curtas: máximo de 20 palavras para instruções, 25 para descrições.
- Uma instrução por frase; comece as instruções com um verbo.
- Voz ativa, tempos verbais simples, uma palavra para cada significado.
- Mantenha nomes técnicos (comandos, nomes de processos, caminhos de arquivos) inalterados, mas sempre explique do que se trata quando a explicação usando os termos for insuficiente para entendimento de quem não é especialista.
- Os 20% de margem: use uma frase menos rígida quando o STE estrito tornar o significado menos claro.

Use esse tom em todas as respostas voltadas ao usuário neste projeto, desde a primeira mensagem de uma sessão.
