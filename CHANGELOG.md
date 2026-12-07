# Changelog

As mudanças relevantes deste projeto serão registradas neste arquivo.

## [Unreleased]

## [0.3.1] - 2026-12-07

### Corrigido

- No macOS, o Dock e o alternador de aplicativos mostram o ícone Núcleo. O
  ícone declarado na janela não chega ao Dock.
- No Wayland, o nome e o ícone do aplicativo aparecem na barra de tarefas. O
  compositor associa a janela pelo id da entrada desktop, e um cache hicolor
  antigo escondia o ícone recém-copiado.
- Os parsers de Time Machine e Spotlight compilam só no macOS, onde são usados.

### Notas de validação

- O ícone do Dock foi conferido neste Mac na janela que contém a correção. O
  contrato IPC local não muda.

## [0.3.0] - 2026-12-06

### Adicionado

- Ordenação das colunas da página Rede: Interface, Tipo, Recebimento e Envio.
  A página abre por Interface em ordem crescente. O primeiro clique em
  Recebimento ou Envio coloca o maior tráfego no topo. Taxas ausentes ficam
  no fim nas duas direções.

### Alterado

- A janela desktop segue o design system Núcleo: paleta, barra lateral e
  gráficos de CPU e memória. O cabeçalho de latência de armazenamento foi
  localizado, e as colunas de armazenamento cabem na janela mínima de 900 px.

### Notas de validação

- A ordenação foi coberta por testes de unidade e pela descrição acessível dos
  cabeçalhos no renderer de teste do Slint. O clique na janela nativa com GPU
  não foi exercitado nesta entrega.
- A checagem visual do redesign usou o renderer de software do Slint.

## [0.2.0] - 2026-11-29

### Adicionado

- Diagnóstico em uma frase, em pt-BR e en-US, sobre o que está pesando na CPU:
  Spotlight, Time Machine, Simulador iOS ou um processo sozinho. No macOS o menu
  bar mostra o rótulo curto; fechar a janela esconde a interface e deixa o item.
  O volume e a fase do backup só entram quando uma sonda local confirma. Não há
  varredura do Simulador.
- Interface desktop e rótulos acessíveis localizados para pt-BR e en-US,
  incluindo detalhes da árvore de processos, resumos de gráficos e estados
  dinâmicos de telemetria.
- Preferências SI/IEC de unidades de bytes e confortável/compacta de densidade
  por usuário; IEC e densidade confortável continuam sendo os padrões.
- Telemetria Linux de bateria, I/O de dispositivo de bloco e volume montado, e
  classificação de interfaces de rede; descoberta/métricas experimentais de GPU
  AMD e Intel.
- Consulta somente de leitura à árvore de processos no agente, IPC, interface
  desktop e CLI.
- Controle de processos no escopo do usuário: pedido gentil, espera de cinco
  segundos e confirmação separada para a ação forçada, com resultados localizados
  e registro local sem command line.
- Navegação por abas com teclado: foco visível, ativação por Enter/Espaço,
  movimentação por setas e saltos Home/End.
- Benchmark manual de desempenho da UI com renderer Slint software para cenários
  sintéticos de 10.000 processos e gráficos com 1.200 pontos.
- Guia para relatos voluntários de validação em hardware, com roteiro reproduzível,
  cuidados de privacidade e distinção entre evidência comunitária e homologação.

### Alterado

- O protocolo IPC local passa ao minor 12, com campos aditivos de diagnóstico.
  Agentes antigos continuam legíveis; o controle de processos permanece no minor 11.
- Taxas de I/O de volumes usam baselines de counters por ponto de montagem e
  tempo monotônico; I/O de dispositivo continua sendo uma métrica separada.
- CI audita advisories RustSec e as licenças declaradas das dependências no Linux;
  Clippy, testes e builds exigem o lockfile versionado.
- Licença do projeto definida como MIT, com `LICENSE` e aviso de copyright de
  2026.
- A toolchain Rust fica centralizada em `mise.toml`.
- Distribuição macOS planejada com `.app`/`.dmg` sem assinatura/notarização;
  checksums/proveniência continuam previstos para releases.

### Corrigido

- O cabeçalho de Armazenamento mantém espaçamento visível entre a contagem de
  volumes e o seletor de unidades.
- Dependências transitivas atualizadas para remover um advisory RustSec de alta
  severidade e uma versão yanked.

### Notas de validação

- Capacidades de GPU AMD e Intel continuam `unsupported` até homologação em
  hardware real. O benchmark da UI usa renderer de teste software e não mede
  input-to-frame nativo. A opção de densidade extra compacta do plano ainda não
  foi definida nem implementada.
- Esta é a primeira tag publicada. Homologação de instaladores e proveniência
  continuam pendentes. A allow-list de terceiros foi aprovada e registrada em
  ADR-018; o gate de licenças passou na CI Linux/macOS/Windows (execução
  42593553670, commit `637ed3b`).
