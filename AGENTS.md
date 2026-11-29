# AGENTS.md — Arquitectura, Diseño y Reglas Operativas

## 1. Visión del Proyecto

Emulador de terminal nativo multiplataforma (Windows / Linux / macOS) ultra liviano (**< 60 MB RAM**, 100% Rust nativo, sin WebView, Electron ni Tauri), diseñado específicamente para orquestar agentes de IA en CLI.

### Diseño y Estética Minimalista
- **Paleta oscura estricta**:
  - Fondo principal de terminal: `#111315`
  - Sidebar (explorador + Git): `#0D0F10`
  - Bordes y divisores: `1px solid #1F2326`
- **Cero ruido visual**: Prohibido el uso de tarjetas anidadas, sombras pesadas o barras de herramientas recargadas.
- **Layout funcional**: Explorador de proyecto con estado Git integrado a la izquierda y pestañas de terminal de alto rendimiento a la derecha.

---

## 2. Fronteras Estrictas entre Crates

El workspace se divide en 4 crates con responsabilidades aisladas:

- **`term-core`**: Manejo de PTY (`portable-pty`), parser VT/ANSI (`vte`) y grilla de celdas en memoria. **Prohibido importar dependencias de UI (`eframe`/`egui`).**
- **`project-tree`**: Lectura y recorrido de archivos respetando `.gitignore` (`ignore`), monitoreo de cambios en sistema de archivos (`notify`) y consulta de estado Git (`git2`). **Prohibido importar dependencias de UI (`eframe`/`egui`).**
- **`app-config`**: Lectura y escritura de configuración en formato TOML (`serde`, `toml`) y definición de valores por defecto (tema oscuro minimalista, tipografía y shell según sistema operativo). **Prohibido importar dependencias de UI.**
- **`app-ui`**: Único crate autorizado para depender de `eframe` y `egui`. Responsable del renderizado GPU (`wgpu`), layout de paneles, gestión de pestañas y despacho de eventos de teclado y ratón hacia los crates base.

---

## 3. Reglas Operativas y Control de Errores (Estricto)

1. **Tope de 2 intentos**:
   - Si un enfoque o fix de compilación/runtime falla **2 veces consecutivas**, **DETENERSE de inmediato**, revertir los cambios fallidos (`git checkout -- <archivo>`) y escalar al usuario explicando:
     1. Qué se intentó.
     2. El error exacto devuelto por la herramienta o compilador.
     3. Qué decisión técnica o aclaración falta.
   - **Prohibido adivinar APIs o probar variaciones a ciegas.**

2. **Diagnóstico antes de editar**:
   - Leer siempre el error completo de `rustc` o inspeccionar la definición real del crate/tipo antes de modificar cualquier línea de código.

3. **Diffs mínimos e higiene**:
   - No tocar archivos fuera del alcance de la tarea actual.
   - No dejar código muerto ni silenciar advertencias con `#[allow(dead_code)]`.
   - **Prohibido usar `.unwrap()` o `.expect()` en código de runtime**: todo flujo falible debe propagarse y manejarse explícitamente mediante `Result`, `Option` y el operador `?` (`thiserror` en librerías, `anyhow` en la capa de aplicación).

4. **Dependencias y comandos**:
   - No modificar archivos `Cargo.toml` sin permiso explícito del usuario.
   - Ejecutar siempre comandos acotados y no interactivos (por ejemplo, `cargo check -p <crate>`).

- **Economía de contexto:** No leas archivos enteros si conocés la función o rango de líneas; usá lecturas acotadas y nunca releas un archivo que acabás de editar salvo que falle `cargo check`.
- **Verificación liviana:** Usá siempre `cargo check -p <crate>` en lugar de `cargo build --release` o `--workspace`, salvo que el usuario pida explícitamente una build release.
- **Sin exploración innecesaria:** No ejecutes `find`, `ls` ni leas `Cargo.toml`/`Cargo.lock` si ya sabés qué archivo modificar.