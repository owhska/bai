# Plano do Projeto — `bai` (Multiplexador de Terminal para Agentes de IA)

> Multiplexador de terminal em Rust inspirado no `tmux` / `kitty`, focado em **orquestração de agentes de IA**, com **sessões em vertical tabs (sidebar recolhível)**, **revisão de diffs estilo GitHub/GitLab** e **aba Git integrada** via `git2`.

---

## 1. Estado Atual & Decisões Definidas

- **Interface & Tema:** TUI em Rust (`ratatui` + `crossterm`) com bordas arredondadas (`BorderType::Rounded`) e tema **IntelliJ IDEA New UI Dark** (`#1E1F22`, `#2B2D30`, azul `#3574F0`, verde `#6AAB73`, laranja `#CF8E6D`, diff `#18191C`).
- **Sidebar de sessões (`Projects`):** abas verticais na lateral esquerda, **recolhível** (`F4` / `Alt+s`) e **redimensionável com o mouse**.
- **Sessões reais por projeto:** cada sessão possui seu próprio diretório (`cwd`), lista de panes, direção de split e contexto Git/Diff independente.
  - `Alt+c`: nova sessão pedindo o caminho do projeto (suporta `~/`).
  - `Alt+o`: abrir/trocar pasta do projeto na sessão atual.
  - `Alt+d`: fechar sessão ativa.
- **Panes reais estilo tmux/kitty:** emulação com `portable-pty` + `vt100` preservando **cores ANSI/24-bit, negrito, itálico, sublinhado, inverso e cursor real**.
  - `Alt+\` (ou `Alt+|`): split vertical (lado a lado).
  - `Alt+-` (ou `Alt+h`): split horizontal (empilhado).
  - `Alt+n`: novo pane na direção atual da sessão.
  - `Alt+x`: fechar pane ativo.
  - `Alt+Tab` ou clique: trocar foco.
- **Diff real via `git2` (`F2` / `2:Diff`):**
  - Usa `diff_tree_to_workdir_with_index` (arquivos **staged não somem** da lista).
  - Otimizado para desempenho (ignora `target/` e `node_modules/`, limite de 64 KB por arquivo, 60 arquivos, 400 linhas/hunk).
  - Modos **Split** (pareando `-` e `+` lado a lado com divisória central) e **Unified** (gutter duplo `old new │`), alternáveis com `v`.
  - Botão clicável **`+ Stage` / `Unstage`** no cabeçalho (ou tecla `Space`).
  - Protegido contra estouro de buffer na lista de arquivos + *panic hook* que restaura o terminal e desliga o `mouse capture`.
- **Aba Git (`F3` / `3:Git`):** `status` (com branch atual), `stage/unstage` (`Space`), `stage all` (`a`), `unstage all` (`u`), `discard` (`x`), `commit` (`c`), `refresh` (`r`/`F5`) e `log` dos últimos 15 commits.
- **Atalhos sem conflito com Kitty:** `F1`/`F2`/`F3` para abas, `F4` para sidebar e `F5` para refresh (além de `Alt+...` e mouse).

---

## 2. Arquitetura & Stack

| Camada | Crate | Papel |
|---|---|---|
| Interface TUI | `ratatui` + `crossterm` | Layouts, abas, panes, cores 24-bit e eventos de teclado/mouse. |
| Terminal Emulado | `portable-pty` + `vt100` | Execução de shells e agentes reais dentro de cada pane. |
| Git & Diffs | `git2` | Status, stage/unstage, discard, commit, log e diffs reais. |
| Syntax Highlight (futuro) | `syntect` | Destaque de sintaxe dentro dos diffs. |
| Configuração (futuro) | `serde` + `toml` | Arquivo `~/.config/bai/config.toml`. |

---

## 3. Atalhos de Referência

| Atalho | Ação |
|---|---|
| `F1` / `F2` / `F3` (ou clique) | Trocar aba (`Chats` / `Diff` / `Git`) |
| `F4` / `Alt+s` | Mostrar / recolher sidebar |
| `F5` / `r` | Atualizar `Git` e `Diff` |
| `Alt+c` / `Alt+o` / `Alt+d` | Nova sessão (caminho) / abrir pasta na sessão / fechar sessão |
| `Alt+\` / `Alt+-` / `Alt+n` / `Alt+x` | Split vertical / horizontal / novo pane / fechar pane |
| `Alt+Tab` ou clique | Trocar foco entre panes |
| `v` (no Diff) | Alternar **Split / Unified** |
| `Space` (no Diff ou Git) | **Stage / Unstage** do arquivo atual |
| `j`/`k`, `n`/`p`, `a`, `x` | Navegar arquivos/hunks, Accept/Reject (Diff) ou Stage All/Discard (Git) |
| `Alt+q` | Sair |

---

## 4. Roadmap — Próximos Passos

### Concluído
- [x] Protótipo em `ratatui` + `crossterm` com tema IntelliJ New UI Dark.
- [x] Sidebar recolhível e redimensionável com sessões reais (cada uma com seu `cwd` e panes).
- [x] Panes reais com `portable-pty` + `vt100` (cores true-color e cursor real).
- [x] Splits verticais (`Alt+\`) e horizontais (`Alt+-`).
- [x] Diff real com `git2` (`Split` pareado e `Unified`), otimizado para repos grandes.
- [x] Botão clicável `+ Stage` / `Unstage` no `Diff` sem sumir arquivos staged.
- [x] Aba `Git` com `status`, `stage/unstage`, `stage all`, `unstage all`, `discard`, `commit` e `log`.
- [x] Atalhos `F1–F5` sem conflito com Kitty + *panic hook* de segurança.

### Próxima Sprint — Design & Profundidade Visual
- [ ] **Camadas de elevação (surface hierarchy):** usar pelo menos 4 níveis distintos de fundo no tema IntelliJ Dark em vez de tudo no mesmo tom:
  - Canvas base mais fundo: `#16171A` (atrás dos cards e espaços entre painéis).
  - Tool windows (sidebar / lista de arquivos / barra de status): `#232529`.
  - Cards / painéis ativos e área de foco: `#2B2D30` com borda destacada `#3574F0`.
  - Área de código / diff: `#1B1C20` (rebaixada, sensação de "inset").
- [ ] **Espaçamento e respiro (padding/margins):** adicionar gap de 1 coluna/linha entre sidebar, panes e cards para criar separação física clara em vez de bordas coladas.
- [ ] **Contraste entre foco e inativo:** pane/painel ativo com borda mais brilhante (`BorderType::Thick` ou azul `#3574F0` + título em destaque) e painéis inativos com borda sutil (`#323439`) e título esmaecido.
- [ ] **Cabeçalhos e abas com destaque de elevação:** aba ativa estilo *pill* / faixa superior preenchida (`bg: #2E436E`, `fg: #DFE1E5`) em vez de apenas texto sublinhado.
- [ ] **Sombras sutis / divisórias com profundidade:** barra lateral e cabeçalhos com borda inferior/direita mais escura (`#101113`) simulando sombra de painel.

### Próxima Sprint — Usabilidade & Diff Real por Hunk
- [ ] **Scroll vertical** dentro do `Diff` (Split e Unified) e no buffer do `vt100` (histórico de saída do terminal).
- [ ] **Redimensionamento por mouse** também em divisórias horizontais (entre panes empilhados).
- [ ] **Accept / Reject de hunk real** (aplicar ou reverter apenas o hunk selecionado via `git2`).
- [ ] **Diff de commit** ao selecionar um item no `Log` da aba `3:Git`.
- [ ] Renomear sessões e indicador visual de pane/sessão com alterações não comitadas.

### Sprint Futura — Foco em Agentes de IA & Polimento
- [ ] Refatorar `src/main.rs` em módulos (`app.rs`, `pty.rs`, `git.rs`, `ui/`).
- [ ] Isolamento opcional por **`git worktree`** (um diff limpo por agente/pane).
- [ ] Filtro no `2:Diff`: **Projeto Geral** vs. **Por Sessão/Agente**.
- [ ] Syntax highlighting com `syntect` nos diffs.
- [ ] Arquivo de configuração (`~/.config/bai/config.toml`) para tema, atalhos e largura inicial da sidebar.
