# ADR-005: frase de lentidão no menu bar

- **Status:** Aceito
- **Data:** 2026-11-28
- **Referência:** plano mestre, seções 2 e 4.1; ADR-002 e ADR-004.

## Contexto

O Monitor de Atividade não diz o que está deixando o Mac lento. Os casos já
vistos foram o Spotlight (`mds_stores`), um backup do Time Machine e o
Simulador iOS. O Acarí continua dono da limpeza de disco. Este monitor precisa
nomear a causa, sem virar outro consumidor pesado e sem inventar volume,
fase de backup ou tamanho de simulador.

## Decisão

O agente calcula uma frase e um rótulo curto a cada amostra, a partir dos
processos já coletados. A GUI só exibe. No macOS, um item de menu bar mostra o
rótulo; a frase completa fica no menu e na janela. Fechar a janela esconde o
app e deixa o item; encerrar é uma ação do menu. O agente de coleta não é
encerrado junto.

No macOS, no máximo a cada 20 segundos e só quando a família de processos
correspondente está presente:

- `tmutil status` indica se há backup em andamento e uma fase conhecida;
- `lsof` no processo mais pesado do Spotlight, com tempo-limite e leitura
  limitada, serve só para extrair o nome de um volume. O caminho não entra na
  frase, no log nem no IPC.

Sem essa evidência, a frase fala de CPU e duração do processo mais pesado da
família, e não cita volume nem fase. Não há varredura de `CoreSimulator`.

Em Linux e Windows a mesma frase aparece na janela. Não há item de menu bar
nesses sistemas neste incremento.

Limites de CPU que tornam uma causa digna de menção: Spotlight e Simulador a
partir de 40% na escala já usada na tabela de processos; um processo avulso a
partir de 80%; Time Machine também quando `tmutil` confirma backup, mesmo com
pouca CPU. A causa principal é a de maior CPU entre as que passaram do limite.
Um backup confirmado entra mesmo abaixo do limite e, se outra causa for maior,
aparece como complemento.

## Alternativas consideradas

- **Novo aplicativo:** rejeitado. A coleta, o IPC e a janela já existem.
- **Calcular a frase na GUI:** rejeitado. A GUI não coleta, e a CLI precisa da
  mesma frase.
- **Caminhar o diretório do Simulador ou ler a linha de comando:** rejeitado.
  O primeiro é pesado; o segundo amplia dado sensível fora deste slice.
- **Afirmar o volume só porque a indexação está habilitada:** rejeitado.
  Habilitada não significa que o Spotlight está indexando aquele volume agora.

## Consequências e revisão

O snapshot e o status IPC passam a carregar a frase. Clientes antigos ignoram
os campos novos. Reabrir a decisão se a sonda de `lsof` ou `tmutil` atrasar a
cadência de coleta, ou se o item de menu bar exigir privilégio ou API privada.
