//! Настройки клиента: %APPDATA%\\Amadeus\\settings.json.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::stream::Preset;

/// Адрес сервера по умолчанию (переопределяется при сборке: `MURMUR_SERVER=https://… cargo build`).
pub const DEFAULT_SERVER: &str = match option_env!("MURMUR_SERVER") {
    Some(s) => s,
    None => "https://api.murmurchat.ru",
};

/// Клавиша рации по умолчанию — V (виртуальный код Windows).
pub const DEFAULT_PTT_KEY: u32 = 0x56;

/// Тема оформления.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePref {
    /// Как в Windows (по умолчанию).
    #[default]
    System,
    Dark,
    Light,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))] // галерея (только отладка)
impl ThemePref {
    pub const ALL: [ThemePref; 3] = [ThemePref::System, ThemePref::Dark, ThemePref::Light];

    pub fn label(self) -> &'static str {
        match self {
            ThemePref::System => "Как в Windows",
            ThemePref::Dark => "Тёмная",
            ThemePref::Light => "Светлая",
        }
    }
}

/// Анимации интерфейса.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimPref {
    #[default]
    All,
    /// Только волна речи и анимация подключения.
    Important,
    /// Всё статично.
    Off,
}

/// Как показывать, что человек говорит.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechIndicator {
    #[default]
    Wave,
    /// Обводка вокруг аватара, без волны.
    Ring,
}

/// Пинг в заголовке канала.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PingDisplay {
    #[default]
    WaveAndMs,
    MsOnly,
    Hidden,
}

/// Шумоподавление микрофона.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseMode {
    /// Без шумоподавления (студийный микрофон, тихая комната).
    Off,
    /// Шумоподавление WebRTC — режет верх, голос «глуше».
    Standard,
    /// Лёгкая нейросеть RNNoise (по умолчанию, решение владельца 22.11): +10 мс, дёшево, но белое шипение почти не убирает.
    #[serde(rename = "rnnoise")]
    #[default]
    Light,
    /// Нейросеть DeepFilterNet3: убирает и шум, и шипение, полоса 48 кГц сохраняется; +30 мс.
    Neural,
}

impl NoiseMode {
    pub const ALL: [NoiseMode; 4] = [NoiseMode::Neural, NoiseMode::Light, NoiseMode::Standard, NoiseMode::Off];

    pub fn label(self) -> &'static str {
        match self {
            NoiseMode::Off => "Выключено",
            NoiseMode::Standard => "Обычное (WebRTC)",
            NoiseMode::Light => "Нейросеть, лёгкая (RNNoise)",
            NoiseMode::Neural => "Нейросеть (DeepFilterNet)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server_url: String,
    /// Сессионный токен (лежит в профиле пользователя, как у браузера).
    pub session_token: Option<String>,
    pub last_name: String,
    /// GUID устройства WASAPI; None — системное по умолчанию.
    pub input_device: Option<String>,
    /// Камера (id из `VoiceState.cameras`); None — первая.
    pub camera_device: Option<String>,
    pub output_device: Option<String>,
    pub ptt_enabled: bool,
    pub ptt_key: u32,
    pub echo_cancellation: bool,
    /// Шумоподавление микрофона (старое поле noise_suppression: bool больше не читается).
    pub noise: NoiseMode,
    pub auto_gain: bool,
    pub sounds: bool,
    /// Горячие клавиши (микрофон, звук, выход, остановка трансляции).
    pub hotkeys: crate::hotkeys::Bindings,
    /// Звук при переключении горячими клавишами.
    pub hotkey_sounds: bool,
    /// Играть GIF в ленте чата (иначе — первый кадр).
    pub gif_animate: bool,
    /// Уведомлять: о личных сообщениях, об @упоминаниях, о входящих звонках.
    pub notify_dm: bool,
    pub notify_mention: bool,
    pub notify_call: bool,
    /// Способы: toast Windows (окно не в фокусе), мигание в панели задач, число на значке.
    pub notify_toast: bool,
    pub notify_flash: bool,
    pub notify_badge: bool,
    /// «Не беспокоить»: без звуков и toast.
    pub dnd: crate::notify::Dnd,
    /// Громкость звуков интерфейса, 0–100.
    pub sounds_volume: u8,
    /// Громкость участников по id пользователя (identity), 1.0 = 100%.
    pub user_volume: HashMap<String, f32>,
    /// Заглушённые для себя участники.
    pub user_muted: HashMap<String, bool>,
    /// Качество трансляции по умолчанию (последнее выбранное).
    pub stream_preset: Preset,
    /// Передавать звук окна/системы в трансляции.
    pub stream_audio: bool,
    /// Программы (имя exe в нижнем регистре), чей звук не идёт в трансляцию экрана.
    pub stream_audio_exclude: Vec<String>,
    /// Чем кодировать трансляцию (применяется при следующем запуске трансляции).
    pub stream_encoder: crate::stream::EncoderPref,
    /// Ручной потолок битрейта трансляции, Мбит/с; None — «Авто» (по пресету).
    pub stream_bitrate_mbps: Option<f32>,
    /// Мини-плеер трансляции («окно в окне») появляется сам; выключено — только по кнопке на плитке.
    pub pip_auto: bool,
    /// Окно ОС с плеером — поверх всех окон.
    pub pip_topmost: bool,
    /// Положение (x, y) и ширина панели плеера внутри Murmur.
    pub pip_panel: Option<(f32, f32, f32)>,
    /// Положение (x, y) на экране и ширина окна ОС с плеером.
    pub pip_window: Option<(f32, f32, f32)>,
    /// Физических пикселей на пункт при сохранении координат PiP.
    pub pip_window_ppp: Option<f32>,
    /// Громкость звука трансляций участников по identity (отдельно от голоса).
    pub stream_volume: HashMap<String, f32>,
    /// «Закрыть» прячет окно в трей (выход — меню значка в трее).
    pub close_to_tray: bool,
    /// Запускать вместе с Windows (только у установленной программы).
    pub autostart: bool,
    /// Тема оформления.
    pub theme: ThemePref,
    /// Анимации: None — по системной настройке Windows («Показывать анимацию» выкл. → «Выкл.», иначе «Все»).
    pub animations: Option<AnimPref>,
    /// Останавливать анимации, когда окно свёрнуто или не в фокусе.
    pub pause_anim_in_background: bool,
    pub speech_indicator: SpeechIndicator,
    pub ping_display: PingDisplay,
    /// Компактные плитки участников (≈200×68).
    pub compact_tiles: bool,
    /// Живой кот в заголовке окна (моргает, шевелит ушами).
    pub live_cat: bool,
    /// Последний открытый сервер.
    pub last_server: Option<i64>,
    /// Свёрнутые категории каналов (id).
    pub collapsed_categories: Vec<i64>,
    /// Показывать друзьям и соседям по серверам, во что я играю.
    pub share_activity: bool,
    /// «Не выходить» на экране входа: сохранять сеанс между запусками.
    pub stay_signed_in: bool,
    /// Свернуть «Не в сети» в списке друзей.
    pub friends_offline_open: bool,
    /// Показан список участников справа (на сервере).
    pub members_open: bool,
    /// Недавние эмодзи (панель эмодзи), новые — первыми.
    pub recent_emoji: Vec<String>,
    /// Громкость микрофона, 1.0 = 100 % (0–2).
    pub mic_volume: f32,
    /// Общая громкость звука собеседников и трансляций, 1.0 = 100 % (0–2).
    pub output_volume: f32,
    /// Автоматическая чувствительность порога (режим «Голосом»).
    pub vad_auto: bool,
    /// Ручной порог микрофона (шкала индикатора 0..1).
    pub vad_threshold: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER.to_string(),
            session_token: None,
            last_name: String::new(),
            input_device: None,
            camera_device: None,
            output_device: None,
            ptt_enabled: false,
            ptt_key: DEFAULT_PTT_KEY,
            echo_cancellation: true,
            noise: NoiseMode::default(),
            auto_gain: true,
            sounds: true,
            hotkeys: Default::default(),
            hotkey_sounds: true,
            gif_animate: true,
            notify_dm: true,
            notify_mention: true,
            notify_call: true,
            notify_toast: true,
            notify_flash: true,
            notify_badge: true,
            dnd: Default::default(),
            sounds_volume: 60,
            user_volume: HashMap::new(),
            user_muted: HashMap::new(),
            stream_preset: Preset::default(),
            stream_audio: true,
            stream_audio_exclude: Vec::new(),
            stream_encoder: crate::stream::EncoderPref::Auto,
            stream_bitrate_mbps: None,
            pip_auto: true,
            pip_topmost: true,
            pip_panel: None,
            pip_window: None,
            pip_window_ppp: None,
            stream_volume: HashMap::new(),
            close_to_tray: true,
            autostart: true,
            theme: ThemePref::default(),
            animations: None,
            pause_anim_in_background: true,
            speech_indicator: SpeechIndicator::default(),
            ping_display: PingDisplay::default(),
            compact_tiles: false,
            live_cat: true,
            last_server: None,
            collapsed_categories: Vec::new(),
            share_activity: true,
            stay_signed_in: true,
            friends_offline_open: false,
            members_open: true,
            recent_emoji: Vec::new(),
            mic_volume: 1.0,
            output_volume: 1.0,
            vad_auto: true,
            vad_threshold: crate::gate::DEFAULT_THRESHOLD,
        }
    }
}

/// Каталог настроек: `MURMUR_CONFIG_DIR` (например, второй клиент на том же ПК) или %APPDATA%\\Amadeus.
fn path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MURMUR_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("settings.json"));
    }
    directories::ProjectDirs::from("", "", "Amadeus").map(|d| d.config_dir().join("settings.json"))
}

/// Файл лога рядом с настройками (при старте больше 2 МБ — начинается заново).
pub fn log_path() -> Option<PathBuf> {
    path().map(|p| p.with_file_name("murmur.log"))
}

impl Settings {
    pub fn load() -> Self {
        let Some(p) = path() else { return Self::default() };
        match std::fs::read(&p) {
            Ok(bytes) => {
                let s: Self = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                    // Одно плохое поле не должно стирать токен, громкости и всё остальное: сохраняем копию и разбираем по полям.
                    let bad = p.with_extension("json.bad");
                    match std::fs::write(&bad, &bytes) {
                        Ok(()) => log::warn!("settings.json повреждён ({e}); копия — {}, читаю по полям", bad.display()),
                        Err(we) => log::warn!("settings.json повреждён ({e}); копию сохранить не удалось: {we}; читаю по полям"),
                    }
                    Self::lenient(&bytes)
                });
                s
            }
            Err(_) => Self::default(),
        }
    }

    /// Разбор по полям: что читается — берём, плохие поля остаются по умолчанию.
    fn lenient(bytes: &[u8]) -> Self {
        let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return Self::default();
        };
        let Ok(serde_json::Value::Object(mut ok)) = serde_json::to_value(Self::default()) else {
            return Self::default();
        };
        for (k, v) in map {
            let prev = ok.insert(k.clone(), v);
            if serde_json::from_value::<Self>(serde_json::Value::Object(ok.clone())).is_err() {
                log::warn!("settings.json: поле «{k}» не читается — по умолчанию");
                match prev {
                    Some(p) => ok.insert(k, p),
                    None => ok.remove(&k),
                };
            }
        }
        serde_json::from_value(serde_json::Value::Object(ok)).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = p.with_extension("json.tmp");
        match serde_json::to_vec_pretty(self) {
            Ok(bytes) => {
                match std::fs::write(&tmp, bytes) {
                    Ok(()) => {
                        if let Err(e) = std::fs::rename(&tmp, &p) {
                            log::error!("настройки не сохранены (переименование {}): {e}", p.display());
                        }
                    }
                    Err(e) => log::error!("настройки не сохранены (запись {}): {e}", tmp.display()),
                }
            }
            Err(e) => log::error!("не удалось сохранить настройки: {e}"),
        }
    }

    /// Анимации с учётом системной настройки Windows (если пользователь не выбирал сам).
    pub fn animations_effective(&self) -> AnimPref {
        self.animations.unwrap_or_else(|| if crate::anim::system_animations_enabled() { AnimPref::All } else { AnimPref::Off })
    }

    pub fn volume_of(&self, identity: &str) -> f32 {
        self.user_volume.get(identity).copied().unwrap_or(1.0)
    }

    pub fn stream_volume_of(&self, identity: &str) -> f32 {
        self.stream_volume.get(identity).copied().unwrap_or(1.0)
    }

    pub fn is_user_muted(&self, identity: &str) -> bool {
        self.user_muted.get(identity).copied().unwrap_or(false)
    }

    /// Итоговая громкость участника для WebRTC (с учётом «заглушить для себя»).
    pub fn effective_volume(&self, identity: &str) -> f32 {
        if self.is_user_muted(identity) { 0.0 } else { self.volume_of(identity) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_bad_field_keeps_the_rest() {
        let s = Settings::lenient(r#"{"session_token":"abc","theme":"нет-такой-темы","sounds_volume":"громко","sounds":false}"#.as_bytes());
        assert_eq!(s.session_token.as_deref(), Some("abc"));
        assert_eq!(s.theme, ThemePref::System);
        assert_eq!(s.sounds_volume, Settings::default().sounds_volume);
        assert!(!s.sounds);
        // не объект / мусор — по умолчанию
        assert_eq!(Settings::lenient(b"[1,2]").session_token, None);
        assert_eq!(Settings::lenient(b"not json").session_token, None);
    }

    #[test]
    fn settings_old_file_has_empty_exclude() {
        let s: Settings = serde_json::from_str(r#"{"stream_audio":true}"#).unwrap();
        assert!(s.stream_audio_exclude.is_empty());
    }

    #[test]
    fn old_settings_default_theme() {
        let s: Settings = serde_json::from_str(r#"{"noise_suppression":true}"#).unwrap();
        assert_eq!(s.theme, ThemePref::System);
    }

    #[test]
    fn old_settings_default_appearance() {
        let s: Settings = serde_json::from_str(r#"{"sounds":true}"#).unwrap();
        assert_eq!(s.animations, None);
        assert!(s.pause_anim_in_background && s.live_cat && !s.compact_tiles);
        assert_eq!((s.speech_indicator, s.ping_display, s.sounds_volume), (SpeechIndicator::Wave, PingDisplay::WaveAndMs, 60));
    }

    #[test]
    fn old_settings_default_voice() {
        let s: Settings = serde_json::from_str(r#"{"sounds":true}"#).unwrap();
        assert_eq!((s.mic_volume, s.output_volume, s.vad_auto, s.vad_threshold), (1.0, 1.0, true, crate::gate::DEFAULT_THRESHOLD));
    }

    #[test]
    fn old_settings_json_gets_pip_defaults() {
        let s: Settings = serde_json::from_str(r#"{"sounds":true}"#).unwrap();
        assert!(s.pip_auto && s.pip_topmost);
        assert_eq!((s.pip_panel, s.pip_window), (None, None));
        assert_eq!(s.pip_window_ppp, None);
        assert_eq!((s.stream_encoder, s.stream_bitrate_mbps), (crate::stream::EncoderPref::Auto, None));
    }
}
