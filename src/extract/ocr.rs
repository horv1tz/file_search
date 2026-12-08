//! Распознавание текста на картинках (сканы PDF).
//!
//! Собственный движок ([`super::ocr_engine`]): модели PaddleOCR (русский и английский) работают через RTen или ONNX Runtime.
//! Он не зависит от языковых пакетов системы и работает одинаково в Windows, Linux и macOS, без интернета.
//! Модели (около 13 МБ) встраиваются в exe при сборке выпуска; в обычной сборке их можно положить в папку данных
//! (`<данные>/file_search/ocr/`: `det.onnx`, `rec.onnx`, `dict.txt`).
//!
//! Всё, что умеет только движок, спрятано за [`Recognizer`]: остальной код (выбор страниц, лимиты, статусы)
//! проверяется подменой распознавателя.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use anyhow::{Result, bail};

/// Картинка для распознавания: RGBA, 8 бит на канал, непрозрачная.
pub struct Frame<'a> {
    pub rgba: &'a [u8],
    pub width: u32,
    pub height: u32,
}

/// Распознаватель: возвращает текст картинки, строки разделены переводом строки.
pub type Recognizer<'a> = dyn Fn(&Frame) -> Result<String> + 'a;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    #[default]
    Auto,
    Cpu,
    Gpu,
}

impl Device {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Авто",
            Self::Cpu => "CPU",
            Self::Gpu => "GPU",
        }
    }
}

/// Что умеет распознавание на этом компьютере.
#[derive(Debug, Clone)]
pub struct EngineInfo {
    pub available: bool,
    pub backend: Option<&'static str>,
    /// Языки, которыми программа читает сканы; пусто, если распознавания нет.
    pub language: String,
    /// Читает ли движок русский текст (с нашими моделями — да).
    pub russian: bool,
    /// Языки распознавания по отдельности.
    pub languages: Vec<String>,
    /// Пояснение для пользователя: что делать, если распознавание недоступно.
    pub note: String,
}

/// Сведения о распознавании в режиме по умолчанию.
pub fn engine_info() -> EngineInfo {
    engine_info_for(Device::Auto)
}

pub fn engine_info_for(device: Device) -> EngineInfo {
    let mut info = backend::info();
    if !info.available || device == Device::Cpu {
        return info;
    }
    if device == Device::Auto && AUTO_GPU_FAILED.load(Ordering::Relaxed) {
        info.note = "Ошибка при распознавании на GPU. Используется CPU.".into();
        return info;
    }
    match backend::gpu() {
        Ok(_) => info.backend = Some(backend::GPU_NAME),
        Err(reason) if device == Device::Gpu => {
            info.available = false;
            info.backend = None;
            info.language.clear();
            info.russian = false;
            info.languages.clear();
            info.note = reason.to_string();
        }
        Err(_) => {}
    }
    info
}

pub fn available() -> bool {
    engine_info().available
}

/// Сколько страниц распознаётся одновременно: одна. Распознавание и так использует несколько потоков, а каждая
/// одновременная страница добавляет около 100 МБ памяти; компьютер при индексации сканов не должен задыхаться.
const MAX_PARALLEL: usize = 1;
/// После стольких неудач подряд распознавание отключается до перезапуска: один сбойный компонент системы не должен
/// тормозить индексацию остальных файлов.
const MAX_CONSECUTIVE_FAILURES: usize = 3;

static AUTO_GPU_FAILED: AtomicBool = AtomicBool::new(false);
static FAILURES: AtomicUsize = AtomicUsize::new(0);

struct Gate {
    busy: Mutex<usize>,
    freed: Condvar,
}

fn gate() -> &'static Gate {
    static GATE: OnceLock<Gate> = OnceLock::new();
    GATE.get_or_init(|| Gate { busy: Mutex::new(0), freed: Condvar::new() })
}

struct Permit;

impl Permit {
    fn acquire() -> Permit {
        let gate = gate();
        let mut busy = gate.busy.lock().unwrap();
        while *busy >= MAX_PARALLEL {
            busy = gate.freed.wait(busy).unwrap();
        }
        *busy += 1;
        Permit
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let gate = gate();
        *gate.busy.lock().unwrap() -= 1;
        gate.freed.notify_one();
    }
}

/// Распознавание собственным движком, с ограничением числа одновременных страниц и защитой от серии сбоев.
pub fn system(frame: &Frame) -> Result<String> {
    recognize(Device::Auto, frame)
}

fn recognize(device: Device, frame: &Frame) -> Result<String> {
    let _permit = Permit::acquire();
    if device == Device::Gpu {
        return backend::recognize_gpu(frame);
    }
    if device == Device::Auto && !AUTO_GPU_FAILED.load(Ordering::Relaxed) && backend::gpu().is_ok() {
        match backend::recognize_gpu(frame) {
            Ok(text) => return Ok(text),
            Err(error) => {
                AUTO_GPU_FAILED.store(true, Ordering::Relaxed);
                eprintln!("OCR: ошибка GPU ({error:#}). Используется CPU.");
            }
        }
    }
    if FAILURES.load(Ordering::Relaxed) >= MAX_CONSECUTIVE_FAILURES {
        bail!("распознавание отключено до перезапуска после нескольких ошибок подряд");
    }
    match backend::recognize(frame) {
        Ok(text) => {
            FAILURES.store(0, Ordering::Relaxed);
            Ok(text)
        }
        Err(e) => {
            FAILURES.fetch_add(1, Ordering::Relaxed);
            Err(e)
        }
    }
}

/// Распознаватель, если модели найдены.
pub fn system_recognizer() -> Option<&'static Recognizer<'static>> {
    recognizer_for(Device::Auto)
}

pub fn recognizer_for(device: Device) -> Option<&'static Recognizer<'static>> {
    match device {
        Device::Gpu => Some(&|frame| recognize(Device::Gpu, frame)),
        Device::Auto if backend::models_present() => Some(&system),
        Device::Cpu if backend::models_present() => Some(&|frame| recognize(Device::Cpu, frame)),
        _ => None,
    }
}

mod backend {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    use anyhow::{Result, anyhow};

    use super::super::ocr_engine::{Engine, Options};
    use super::{EngineInfo, Frame};

    #[cfg(ocr_embedded)]
    const DET: &[u8] = include_bytes!("../../assets/ocr/det.onnx");
    #[cfg(ocr_embedded)]
    const REC: &[u8] = include_bytes!("../../assets/ocr/rec.onnx");
    #[cfg(ocr_embedded)]
    const DICT: &[u8] = include_bytes!("../../assets/ocr/dict.txt");

    /// Папка, где ищутся модели, если они не встроены: `<данные>/file_search/ocr/`.
    pub fn models_dir() -> PathBuf {
        dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("file_search").join("ocr")
    }

    fn with_models<T>(load: impl FnOnce(&[u8], &[u8], &[u8]) -> Result<T>) -> Result<T> {
        #[cfg(ocr_embedded)]
        return load(DET, REC, DICT);
        #[cfg(not(ocr_embedded))]
        {
            let dir = models_dir();
            let read = |name: &str| {
                std::fs::read(dir.join(name)).map_err(|e| anyhow!("нет файла {} ({e})", dir.join(name).display()))
            };
            load(&read("det.onnx")?, &read("rec.onnx")?, &read("dict.txt")?)
        }
    }

    fn engine() -> Result<&'static Engine, &'static str> {
        static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();
        ENGINE
            .get_or_init(|| {
                with_models(|det, rec, dict| Ok(Engine::load_with(det, rec, dict, Options::default())?))
                    .map_err(|e| format!("не удалось загрузить модели распознавания: {e:#}"))
            })
            .as_ref()
            .map_err(String::as_str)
    }

    #[cfg(target_os = "linux")]
    pub const GPU_NAME: &str = "GPU (CUDA)";
    #[cfg(windows)]
    pub const GPU_NAME: &str = "GPU (DirectML)";
    #[cfg(not(any(target_os = "linux", windows)))]
    pub const GPU_NAME: &str = "GPU";

    pub fn gpu() -> Result<&'static Engine, &'static str> {
        #[cfg(any(target_os = "linux", windows))]
        {
            static GPU: OnceLock<Result<Engine, String>> = OnceLock::new();
            GPU.get_or_init(|| with_models(Engine::load_gpu).map_err(|e| format!("{GPU_NAME} недоступен: {e:#}")))
                .as_ref()
                .map_err(String::as_str)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        Err("Для этой платформы GPU-распознавание недоступно.")
    }

    /// Модели на месте (встроены или лежат в папке данных). Сами модели при этом не загружаются: движок занимает
    /// около 100–250 МБ памяти и поднимается только при первом распознавании.
    pub fn models_present() -> bool {
        if cfg!(ocr_embedded) {
            return true;
        }
        let dir = models_dir();
        ["det.onnx", "rec.onnx", "dict.txt"].iter().all(|f| dir.join(f).is_file())
    }

    pub fn info() -> EngineInfo {
        if models_present() {
            EngineInfo {
                available: true,
                backend: Some("CPU (RTen)"),
                language: "русский и английский".to_string(),
                russian: true,
                languages: vec!["русский".to_string(), "английский".to_string()],
                note: String::new(),
            }
        } else {
            EngineInfo {
                available: false,
                backend: None,
                language: String::new(),
                russian: false,
                languages: Vec::new(),
                note: format!(
                    "Модели распознавания не найдены. Скачайте выпуск программы со встроенными моделями или положите \
                     файлы det.onnx, rec.onnx и dict.txt в папку {}.",
                    models_dir().display()
                ),
            }
        }
    }

    pub fn recognize_gpu(frame: &Frame) -> Result<String> {
        let engine = gpu().map_err(|e| anyhow!("{e}"))?;
        Ok(engine.recognize(frame.rgba, frame.width, frame.height)?)
    }

    pub fn recognize(frame: &Frame) -> Result<String> {
        let engine = engine().map_err(|e| anyhow!("{e}"))?;
        Ok(engine.recognize(frame.rgba, frame.width, frame.height)?)
    }
}
