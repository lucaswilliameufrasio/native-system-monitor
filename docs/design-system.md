# Design System — Native System Monitor (`Núcleo`)

Fonte de verdade da interface desktop (`apps/desktop/ui/main.slint`). Toda decisão visual aponta para uma referência do quadro abaixo, para a identidade do símbolo `Núcleo` (`brand/logo/`), ou para um token medido neste documento.

## 1. Conceito e princípios

**Conceito:** *Instrumento de Silício Calmo* — a sobriedade tipográfica e o respiro de um painel financeiro sério, a precisão estrutural de um app desktop nativo em camadas escuras com bordas hairline de 1 px e gráficos contínuos de observabilidade ao vivo, ancorados na paleta obsidiana + ciano/menta do ícone `Núcleo`.

**Princípios testáveis:**
1. **Hierarquia real antes de enfeite** — um único valor numérico dominante (`28–30 px`) por bloco de leitura e legendas calmas (`11–12 px`), para nunca repetir telas chapadas onde título, frase e número brigam pelo mesmo peso.
2. **Camadas e hairlines no lugar de caixotes** — profundidade vem da escada de luminância (`#090E17 → #0C121E → #101827 → #152033`) e bordas de `1 px` (`#1E2C42`), para nunca voltar a blocos cinza soltos sem separação.
3. **Telemetria contínua, não grade de barras secas** — séries temporais usam curva suave anti-serrilhada com área translúcida sutil e linhas-guia horizontais, preenchendo 100% da largura útil do gráfico.
4. **Cor só marca sinal e estado ativo** — ciano elétrico (`#22D3EE`) para seleção, foco e traço de CPU; menta (`#22E3A0`) para estado saudável do agente e traço de memória; vermelho contido (`#F87171`) apenas em sinais destrutivos. Cartões permanecem neutros.
5. **Honestidade de estado e sem cortes** — dados ausentes ficam como `—` ou frase honesta; legendas e cabeçalhos nunca podem ser decepados na largura padrão (`1120×720`) nem na mínima (`900×600`).

## 2. Quadro de referências

Consultado em `2026-12-02`. Padrões e proporções vêm das referências; marcas, ilustrações e cópias de terceiros ficam fora.

| Ref | Produto | Fonte | Papel no sistema |
| --- | --- | --- | --- |
| A | **Linear** | [linear.app/blog/how-we-redesigned-the-linear-ui-part-ii](https://linear.app/blog/how-we-redesigned-the-linear-ui-part-ii) | Shell desktop escuro: sidebar ancorada de altura total, escada de superfícies por luminância, divisórias hairline de `1 px` e foco técnico sem ruído. |
| B | **Mercury** | [mercury.com](https://mercury.com/) | Hierarquia tipográfica calma, números dominantes legíveis (`28–30 px`), cartões com raio `12 px`, controles limpos e respiro generoso. |
| C | **Vercel Observability** | [vercel.com/products/observability](https://vercel.com/products/observability) | Apresentação de gráficos de telemetria: valor atual e rótulo integrados no topo do card, linha contínua + preenchimento gradiente sutil abaixo da curva e grade horizontal discreta. |
| D | **Mission Center** | [missioncenter.io](https://missioncenter.io/) | Arquitetura de informação de monitor nativo em Rust: CPU total + núcleos lógicos, RAM/Swap, disco/bloco, rede, GPU e processos + detalhes/árvore. |
| E | **Netdata** | [netdata.cloud](https://www.netdata.cloud/) | Disciplina de séries temporais ao vivo: escala legível (`0 / 50 / 100%`), âncoras de tempo (`há 5 min` → `agora`) e leitura imediata de picos. |
| ID | **Núcleo** | [brand/logo/](../brand/logo/) | Identidade própria: chassi obsidiana-marinho, silício ardósia, pulso ciano/menta e frase diagnóstica em faixa fixa de topo. |

## 3. Auditoria do estado anterior (capturas `qa/before`, `2026-12-02`)

Capturas reais via `TestingBackend` (`renderer-software`) em `1120×720`, `900×600` e `1600×900` expuseram defeitos concretos que este redesenho elimina:
1. **Subtítulos truncados na Visão Geral (`1120×720`)**: 5 cartões espremidos em 1 linha cortavam todos os textos secundários com `...`.
2. **Gráficos em “cerca de barras brancas”**: barras verticais de `3 px` encostadas à direita deixavam até 60% do poço preto vazio em `1600×900` e sem grade de leitura.
3. **Bug nas barras de `CPU por núcleo`**: preenchimento centralizado no trilho em vez de ancorado em `x: 0`.
4. **Bug na tabela de `Processos`**: painel de detalhes e árvore inserido entre o cabeçalho da tabela e as linhas, além de `LineEdit` cinza claro gritando sobre o tema escuro.
5. **Bug em `Armazenamento`**: cabeçalhos de `Atividade por dispositivo de bloco` desalinhados dos valores e `"IOPS de gravaç"` cortado.
6. **Bug em `Configurações`**: vão vazio de ~150 px entre título, subtítulo e controles, com rótulos flutuando no centro da linha.
7. **Chrome desconexo**: ícone de 26 px isolado num topo vazio de 800 px acima de uma sidebar flutuante cinza sem borda.

## 4. Tokens semânticos e contraste WCAG 2.1

Implementados em `global Palette` em `apps/desktop/ui/main.slint`. Todos os pares de texto passam WCAG AA (`≥ 4,5:1`) ou AAA (`≥ 7:1`).

| Token | Valor | Papel | Origem | Contraste medido |
| --- | --- | --- | --- | --- |
| `canvas` | `#090E17` | Fundo principal da área de trabalho | ID (`Núcleo`) + A | `text`: **17,65:1** (AAA) |
| `sidebar` | `#0C121E` | Trilho lateral ancorado de altura total | A + ID | `text`: **17,11:1** (AAA) |
| `surface` | `#101827` | Cartões, tabelas e painéis de métricas | A + B | `text`: **16,23:1** (AAA) |
| `surface-alt` | `#152033` | Item ativo, cápsula de controle, linha selecionada | A + B | `text`: **14,91:1** (AAA) |
| `hover` | `#111A2B` | Fundo de hover da navegação | A | `text`: **15,90:1** (AAA) |
| `row-hover` | `#121C2E` | Fundo de hover da linha de processo | A | `text`: **15,58:1** (AAA) |
| `danger-surface` | `#1F1520` | Fundo do botão de confirmação destrutiva | B | `danger`: **6,40:1** (AA) |
| `well` | `#070B12` | Poço interno dos gráficos e área de entrada/busca | C + ID | `accent`: **10,90:1** (AAA) |
| `border` | `#1E2C42` | Divisória hairline `1 px` entre shell, cartões e linhas | A | — |
| `border-strong` | `#2D415E` | Borda de controle interativo, hover e divisória de cabeçalho | A + B | — |
| `text` | `#F1F5FA` | Texto primário e números dominantes | B + A | **14,9–17,6:1** (AAA) |
| `text-secondary` | `#94A7C2` | Rótulos de métricas, metadados e colunas auxiliares | B + A | **6,66–7,88:1** (AA/AAA) |
| `text-subtle` | `#7488A6` | Eixos de gráfico, atalhos e legendas discretas | C + A | **4,92–5,46:1** (AA) |
| `selection` | `#22D3EE` | Acento primário: rail ativo, foco `2 px`, traço de CPU, borda ativa | ID (`Núcleo`) + C | sobre `surface`: **9,83:1** (AAA) |
| `accent-text` | `#04101A` | Texto escuro sobre ação primária preenchida em `selection` | B | sobre `selection`: **10,62:1** (AAA) |
| `status` | `#22E3A0` | Estado positivo do agente e traço de série de memória | ID (`Núcleo`) + E | sobre `surface`: **10,63:1** (AAA) |
| `danger` | `#F87171` | Borda/texto contido em confirmação destrutiva | B | sobre `surface`: **6,42:1** (AA) |

## 5. Tipografia, ritmo, forma e medida em telas largas

- **Família:** fonte nativa da plataforma (SF Pro no macOS, Inter/Sans no Linux, Segoe UI no Windows), sem embarcar fontes novas.
- **Escala:**
  - **Número dominante (Hero KPI):** `28 px` (peso `600`) em cartões de destaque (`CPU total`, `Memória`) e `22 px` (`600`) nos cartões secundários (`Swap`, `Processos`, `Bateria`).
  - **Título da página:** `20 px` (`600`).
  - **Diagnóstico ao vivo (faixa do topo):** `13 px` (`500`).
  - **Cabeçalho de seção / cartão:** `13 px` (`500`–`600`).
  - **Corpo / linhas de tabela:** `13 px` (`400`–`500`).
  - **Rótulos / legendas / eixos:** `11–12 px` (`400`–`500`).
- **Ritmo de espaçamento (base `4 px`):** `20 px` margem da área principal (`14 px` no modo compacto), `16 px` entre grupos distintos (`10 px` compacto), `12 px` dentro de grupos relacionados (`8 px` compacto), `16 px` padding interno em cartões.
- **Forma e material único:** raio `12 px` para cartões e painéis principais (Ref B), `8 px` para itens de navegação, botões e entradas, `6 px` para o ícone `Núcleo` na barra lateral e chips; borda hairline `1 px` (`border`) em todas as superfícies — sem sombras difusas pesadas, sem glass/blur e sem neon decorativo.
- **Medida em canvas largo (`1600×900`+):**
  - Superfícies de trabalho (gráficos de telemetria, tabelas de processos, armazenamento e rede) ocupam a largura útil à direita da sidebar fixa (`228 px`), com padding lateral equilibrado.
  - Telas de formulário/leitura (`Configurações`) limitam a coluna de ajustes a `720 px` para evitar linhas impossíveis de escanear em monitores ultrawide.

## 6. Arquitetura do shell e componentes compartilhados

- **Sidebar ancorada (`228 px`):** altura total à esquerda, fundo `sidebar`, borda direita `1 px` `border`. Topo com ícone `Núcleo` (`26×26`) + título do produto; meio com 6 itens de navegação com ícones vetoriais limpos (`Path` em grade `16×16`), indicador lateral de `3 px` em `selection` e foco visível `2 px`; rodapé com cartão compacto de status do agente (ponto luminoso em `status` quando conectado, idade da amostra e botão de reconexão/registro quando necessário) + dica de atalhos.
- **Faixa de diagnóstico (`44 px`):** topo da coluna principal, separada por divisória `1 px` `border`, exibindo o pulso indicador e a frase do diagnóstico do agente em uma linha limpa.
- **Hero Telemetry Card (`TelemetryChartCard` — Ref B + C + E):** cabeçalho com rótulo secundário + valor dominante `28 px` + subtítulo contextual (sem truncar!) acima de um gráfico contínuo anti-serrilhado (`Image` gerado em Rust com `<0,2 ms`, curva `2,5 px`, gradiente vertical translúcido sob a curva, linhas-guia pontilhadas `25/50/75%`, ponto vivo no último valor e fallback em Slint puro quando renderizado sem imagem).
- **Cartão de métrica secundária (`MetricPanel`):** superfície `surface`, borda `1 px` `border`, raio `12 px`, rótulo `12 px` `text-secondary`, valor `22 px` `text`, detalhe `12 px` `text-secondary` com `wrap` controlado para nunca cortar.
- **Controles segmentados (`RangeChoice`):** cápsula agrupada sobre `well` com borda `1 px` `border`; opção ativa em `surface-alt` com borda `selection` e texto `text`.
- **Tabela de processos e inspetor (Ref A + D):** cabeçalho de busca/filtro escuro (`well` + borda `border-strong`), tabela com cabeçalhos colados diretamente às linhas (nunca separados pelo painel de detalhes!), e painel inspetor + árvore de processos limpo abaixo (ou à direita em telas largas) apenas quando um processo está selecionado.

## 7. Inventário de telas e matriz de estados

| Tela | Ponto de entrada | Estados cobertos | Contratos preservados |
| --- | --- | --- | --- |
| **Visão Geral** | `MainPage.overview` (`Ctrl+1`) | Conectado ao vivo, desconectado/aquecendo (vazio), `900×600`, `1120×720`, `1600×900`, compacto | `cpu-value`, `memory-value`, `swap-value`, `process-count`, `battery-value`, `cpu-history`, `memory-history`, acessibilidade |
| **Processos** | `MainPage.processes` (`Ctrl+2`) | Lista cheia, filtrado sem resultados, selecionado com árvore + detalhes, confirmação gentil/forçada, sem agente | `process_row_hit_target`, ordenação por coluna, `filter-edited`, `process-selected`, `process-action-command` |
| **Desempenho** | `MainPage.performance` (`Ctrl+3`) | `1 min` / `5 min`, múltiplos núcleos CPU (alinhados à esquerda!), GPU presente ou ausente/não suportada | `history-range-selected`, `cpu-cores`, `gpus`, `gpu-status` |
| **Armazenamento** | `MainPage.storage` (`Ctrl+4`) | `SI` / `IEC`, múltiplos volumes, dispositivos de bloco Linux ou ausentes, colunas alinhadas sem corte | `byte-unit-system-selected`, `volumes`, `block-devices`, `volume-status`, `block-device-io-status` |
| **Rede** | `MainPage.network` (`Ctrl+5`) | Interfaces ativas, lista vazia / indisponível | `network-interfaces`, `network-status` |
| **Configurações** | `MainPage.settings` (`Ctrl+,` / `⌘,`) | Idioma (`PT-BR`/`EN`), densidade (`Confortável`/`Compacta`), coluna limitada a `720 px` | `language-selected`, `density-selected`, persistência em `UiSettings` |
| **Barra de menus (macOS)** | `StatusTray` | Barra clara e barra escura (`SystemPalette.color-scheme`) | `menu-bar-icon.png` / `menu-bar-icon-dark.png` `36×36` (`@2x`), `open-requested`, `quit-requested` |

## 8. Diretivas

**MUST**
1. Todo valor de cor vem de `global Palette`; zero cores cruas fora da paleta (exceto renderização interna do bitmap do gráfico vinculada aos mesmos hexes).
2. A sidebar fica ancorada à borda esquerda em altura total com borda `1 px` `border`.
3. A frase diagnóstica do agente aparece exatamente uma vez na faixa superior da área principal.
4. Gráficos de série temporal ocupam 100% da largura do poço, com linhas-guia horizontais e curva contínua.
5. Barras de `CPU por núcleo` começam estritamente em `x: 0`.
6. Cabeçalhos de tabela ficam imediatamente acima das linhas de dados, com colunas alinhadas e sem corte de texto em `1120×720`.
7. Todo controle interativo mantém foco visível (`2 px` em `selection`), alvo clicável confortável e `accessible-label`.

**MUST NOT**
1. Voltar para barras verticais brancas secas nos gráficos de histórico.
2. Usar `LineEdit` claro nativo sobre superfície escura sem container escuro coerente.
3. Pintar cartões inteiros com cor de status ou usar múltiplos acentos competindo (roxo, laranja, amarelo) sem origem.
4. Inserir painel de detalhes entre o cabeçalho da tabela e suas linhas.
5. Deixar texto truncado ou vão vertical morto na configuração padrão (`1120×720`).
6. Copiar logotipos, textos ou composições proprietárias das referências.

## 9. Checklist pré-entrega de tela

- [ ] Cores vêm exclusivamente de `global Palette` e passam contraste AA (`≥ 4,5:1`).
- [ ] Hierarquia clara: um fato dominante por cartão/região, legendas discretas e sem cortes.
- [ ] Captura real renderizada no Slint e inspecionada em `1120×720`, `900×600` e `1600×900` (mais estado vazio/desconectado).
- [ ] Contratos de teste (`ElementHandle`, `accessible-label`, atalhos, persistência) intactos e passando `cargo test -p native-monitor-desktop`.

## 10. Registro

- **2026-12-02:** Redefinição completa do design system após rejeição do visual anterior (capturado e auditado em `qa/before`). Novo quadro de referências fechado com o dono (Linear, Mercury, Vercel Observability, Mission Center e Netdata) harmonizado ao símbolo `Núcleo` (`brand/logo/`).
