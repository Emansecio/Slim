# Documentação do Slim

Este é o índice canônico da documentação versionada. O código define o estado
executável; planos, auditorias, benchmarks e registros datados descrevem o
momento em que foram produzidos.

## Fontes de verdade

| Necessidade | Fonte |
|---|---|
| Regras para agentes | [`../AGENTS.md`](../AGENTS.md) |
| Visão geral e início rápido | [`../README.md`](../README.md) |
| Contrato normativo da TUI | [`DESIGN-SLIM-TUI.md`](DESIGN-SLIM-TUI.md) |
| Decisões de produto | [`DECISOES-GRILL-PRE-IMPLEMENTACAO.md`](DECISOES-GRILL-PRE-IMPLEMENTACAO.md) |
| Plano amplo | [`PLANO-IMPLEMENTACAO.md`](PLANO-IMPLEMENTACAO.md) |
| Referência de CLI/runtime | [`reference/CLI-AND-RUNTIME.md`](reference/CLI-AND-RUNTIME.md) |
| Release/deploy vigente | [`../release/README.md`](../release/README.md) |

## Contratos e propostas

- [`DESIGN-SLIM-TUI.md`](DESIGN-SLIM-TUI.md): contrato visual e funcional da TUI.
- [`DECISOES-GRILL-PRE-IMPLEMENTACAO.md`](DECISOES-GRILL-PRE-IMPLEMENTACAO.md): decisões fechadas e limites.
- [`PLANO-IMPLEMENTACAO.md`](PLANO-IMPLEMENTACAO.md): plano e gates históricos.
- [`PROPOSTA-LSP-JS-TS.md`](PROPOSTA-LSP-JS-TS.md): proposta e implementação nativa de LSP para JavaScript/TypeScript, preservação de Rust e extensão futura para Python.
- [`mockups/tui-redesign.html`](mockups/tui-redesign.html): mockup navegável da revisão visual de 18/10/2026 (proposta histórica; o contrato vigente é [`DESIGN-SLIM-TUI.md`](DESIGN-SLIM-TUI.md)).

## Validação e estudos

- [Sugestões do Pi para o Slim (2026-09-22)](../analysis_outputs/2026-09-22-SUGESTOES-PI-PARA-SLIM.md): propostas por prioridade e riscos.
- [`../tests/README.md`](../tests/README.md): seleção de testes, limites de carga e timings locais.
- [`VALIDACAO-VIABILIDADE-RATATUI-GROK-BUILD.md`](VALIDACAO-VIABILIDADE-RATATUI-GROK-BUILD.md): POCs e viabilidade.
- [`INSIGHTS-MINI-SWE-AGENT-GROK-BUILD.md`](INSIGHTS-MINI-SWE-AGENT-GROK-BUILD.md): estudo histórico.
- [`../analysis_outputs/README.md`](../analysis_outputs/README.md): índice de auditorias e evidências datadas.
- [`../poc/README.md`](../poc/README.md): POCs históricas preservadas.

## Histórico preservado

- [`history/RULES-legacy.md`](history/RULES-legacy.md): antigo protocolo consultivo de evidência e log de incidentes.
- [`history/AUDIT-SLIM-TUI-TRACKER.md`](history/AUDIT-SLIM-TUI-TRACKER.md): tracker histórico e evidências da TUI.
- [`history/HARNESS-V2-TRACKER.md`](history/HARNESS-V2-TRACKER.md): tracker concluído (10/10) do harness durável v2.
- [`history/PROXIMAS-ETAPAS-AGENTE.md`](history/PROXIMAS-ETAPAS-AGENTE.md): fila histórica de etapas anteriores.
- [`history/RUST-CLI.md`](history/RUST-CLI.md): mapa histórico de arquitetura e paridade Rust.
- [`history/README-2026-09-20.md`](history/README-2026-09-20.md): antigo README detalhado.
- [`history/PROJECT-INDEX-2026-09-06.md`](history/PROJECT-INDEX-2026-09-06.md): índice anterior, mantido como registro.
- [`../CHANGELOG.md`](../CHANGELOG.md): evolução histórica do projeto.
- [`../release/history/`](../release/history/): registros antigos de deploy.

Ao mover ou criar documentação, atualize este índice e valide links relativos.
Não replique contagens, hashes ou estado de deploy em múltiplas fontes vigentes.
