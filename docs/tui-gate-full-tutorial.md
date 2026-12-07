# Tutorial: Adicionando um `gate-full` no final de um Loop pela TUI

Este guia mostra como transformar um loop padrão (ex.: `worker-reviewer` ou `worker-reviewer-critic`) em um fluxo de dois níveis (`gate` rápido durante as iterações + `gate-full` pesado antes de fechar `PASS`) usando apenas a TUI do `tchelvis`.

---

## Passo a Passo

### 1. Abra a aba de Loops na TUI
1. No repositório do projeto, execute:
   ```bash
   tchelvis tui
   ```
2. Vá para a aba **`[2] Workflows & Loops`** pressionando `F2` ou `Alt+2` (ou `]`).
3. Entre na sub-aba **`[2] Loops`** pressionando `2`.
4. Na lista da esquerda (`j`/`k` ou `↑`/`↓`), selecione o loop desejado (ex.: `worker-reviewer` ou `worker-reviewer-critic`).

### 2. Adicione um novo estágio de Gate no final
1. Pressione **`G`** para adicionar um Gate vazio ao final da lista de estágios (ou **`a`** para abrir o seletor *Add Stage* e escolher *Gate Stage (Empty)* ou *Gate Stage (From Template)*).
2. Pressione **`Tab`** (ou `l` / `Enter`) para mover o foco para os cards de estágios à direita.
3. Navegue com `j`/`k` até o card do novo gate no final e pressione **`Enter`** para abrir o modal de edição do estágio.

### 3. Configure o `gate-full`
No modal do novo gate (`j`/`k` para navegar entre campos, `Enter` para editar):
1. **`id`**: altere para `gate-full`.
2. **`Add check (command)`** (e remova o check placeholder padrão com `Remove last check` se necessário): informe o comando completo da sua stack, por exemplo:
   - Se usar script por projeto (recomendado): `sh .loops/gate-full.sh`
   - Rust: `cargo clippy --all-targets -- -D warnings && cargo test`
   - Go: `golangci-lint run && go test ./...`
   - Android: `./gradlew lintDebug testDebugUnitTest`
3. **`writes`**: defina `gate-full.log` (para guardar a saída sem sobrescrever `gate.log`).
4. **`on_pass`**: pressione `Enter` e escolha **`done`**.
5. **`on_fail`**: pressione `Enter` e escolha **`implement`** (para devolver ao `worker` caso o gate pesado falhe).
6. Pressione **`Esc`** para fechar o modal do `gate-full`.

### 4. Conecte o último estágio de revisão ao `gate-full`
1. Ainda nos cards de estágios, selecione o card **`review`** (ou **`critic`**, no `worker-reviewer-critic`).
2. Pressione **`Enter`** para abrir o modal de edição.
3. Vá até **`on_pass`**, pressione **`Enter`** e troque de `done` para **`gate-full`**.
4. Pressione **`Esc`** para fechar o modal.

> [!TIP]
> Se o `gate` inicial (entre `implement` e `review`) rodar só checagens rápidas (ex.: `sh .loops/gate-quick.sh` ou `cargo check --all-targets && cargo test --lib`), o `worker` itera rápido nos retries e o `gate-full` só roda depois que `review` (e `critic`) aprovarem.

### 5. Valide, inspecione o TOML e salve
1. Confira o diagrama ASCII e o **Validation Log** no painel inferior — não deve haver erros de transição ou ciclos inválidos.
2. *(Opcional)* Pressione **`v`** para abrir o modal com o TOML gerado.
3. Pressione **`s`** para salvar em `.loops/loops/<nome>.toml`.
   - Se você editou um **preset** (ex.: `worker-reviewer`), a TUI pedirá confirmação (`y`) para copiar/salvar como definição local do repositório em `.loops/loops/`.
