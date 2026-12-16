//! Open-Meteo forecasts for a configured location. The location comes only
//! from `hearth/weather.json`; nothing is geolocated.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

const HOURS: usize = 6;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub unit: Unit,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    #[default]
    Celsius,
    Fahrenheit,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WeatherState {
    pub location: Option<String>,
    /// "C" or "F".
    pub unit: String,
    pub fetched_at_ms: u64,
    pub current: Current,
    pub today: Today,
    pub hours: Vec<Hour>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Current {
    pub temperature: f64,
    pub apparent: f64,
    pub code: u8,
    pub description: String,
    pub humidity: u8,
    pub wind_kmh: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Today {
    pub max: f64,
    pub min: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Hour {
    /// Local "HH:MM".
    pub time: String,
    pub temperature: f64,
    pub code: u8,
}

pub fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("hearth/weather.json"))
}

pub fn load_config(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("No weather location; write {}", path.display()))?;
    let config: Config = serde_json::from_str(&text).context("Invalid weather.json")?;
    ensure!(
        (-90.0..=90.0).contains(&config.latitude) && (-180.0..=180.0).contains(&config.longitude),
        "weather.json latitude must be -90..90 and longitude -180..180"
    );
    Ok(config)
}

pub fn url(config: &Config) -> String {
    format!(
        "https://api.open-meteo.com/v1/forecast?latitude={:.4}&longitude={:.4}\
         &current=temperature_2m,apparent_temperature,weather_code,relative_humidity_2m,wind_speed_10m\
         &hourly=temperature_2m,weather_code&daily=temperature_2m_max,temperature_2m_min\
         &timezone=auto&forecast_days=2&temperature_unit={}",
        config.latitude,
        config.longitude,
        match config.unit {
            Unit::Celsius => "celsius",
            Unit::Fahrenheit => "fahrenheit",
        }
    )
}

/// WMO weather interpretation codes as Open-Meteo reports them.
pub fn description(code: u8) -> &'static str {
    match code {
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Fog",
        51 | 53 | 55 => "Drizzle",
        56 | 57 => "Freezing drizzle",
        61 => "Light rain",
        63 => "Rain",
        65 => "Heavy rain",
        66 | 67 => "Freezing rain",
        71 => "Light snow",
        73 => "Snow",
        75 => "Heavy snow",
        77 => "Snow grains",
        80..=82 => "Rain showers",
        85 | 86 => "Snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Thunderstorm with hail",
        _ => "Unknown conditions",
    }
}

fn number(value: &Value, what: &str) -> Result<f64> {
    value
        .as_f64()
        .filter(|n| n.is_finite())
        .with_context(|| format!("Forecast lacks {what}"))
}

fn code(value: &Value) -> Result<u8> {
    value
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
        .context("Forecast has an invalid weather code")
}

pub fn parse(body: &str, config: &Config, fetched_at_ms: u64) -> Result<WeatherState> {
    let root: Value = serde_json::from_str(body).context("Forecast is not JSON")?;
    if root["error"].as_bool() == Some(true) {
        bail!(
            "Open-Meteo refused the request: {}",
            root["reason"].as_str().unwrap_or("no reason")
        );
    }
    let current = &root["current"];
    let now = current["time"]
        .as_str()
        .context("Forecast lacks the current time")?;
    let hour_start = now.get(..13).context("Malformed current time")?;
    let times = root["hourly"]["time"]
        .as_array()
        .context("Forecast lacks hourly times")?;
    let temperatures = root["hourly"]["temperature_2m"]
        .as_array()
        .context("Forecast lacks hourly temperatures")?;
    let codes = root["hourly"]["weather_code"]
        .as_array()
        .context("Forecast lacks hourly codes")?;
    let first = times
        .iter()
        .position(|t| t.as_str().is_some_and(|t| t.get(..13) >= Some(hour_start)))
        .context("Forecast has no hours ahead")?;
    let mut hours = Vec::new();
    for index in first..(first + HOURS).min(times.len()) {
        let time = times[index].as_str().unwrap_or_default();
        hours.push(Hour {
            time: time.get(11..16).context("Malformed hourly time")?.into(),
            temperature: number(&temperatures[index], "an hourly temperature")?,
            code: code(&codes[index])?,
        });
    }
    let current_code = code(&current["weather_code"])?;
    let humidity = number(&current["relative_humidity_2m"], "humidity")?;
    Ok(WeatherState {
        location: config.name.clone(),
        unit: match config.unit {
            Unit::Celsius => "C",
            Unit::Fahrenheit => "F",
        }
        .into(),
        fetched_at_ms,
        current: Current {
            temperature: number(&current["temperature_2m"], "the temperature")?,
            apparent: number(&current["apparent_temperature"], "the apparent temperature")?,
            code: current_code,
            description: description(current_code).into(),
            humidity: humidity.clamp(0.0, 100.0).round() as u8,
            wind_kmh: number(&current["wind_speed_10m"], "the wind speed")?,
        },
        today: Today {
            max: number(&root["daily"]["temperature_2m_max"][0], "today's high")?,
            min: number(&root["daily"]["temperature_2m_min"][0], "today's low")?,
        },
        hours,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            latitude: 51.5,
            longitude: -0.12,
            name: Some("Home".into()),
            unit: Unit::Celsius,
        }
    }

    const BODY: &str = r#"{"current":{"time":"2026-12-15T14:15","temperature_2m":7.4,"apparent_temperature":4.9,"weather_code":61,"relative_humidity_2m":88,"wind_speed_10m":14.2},
      "hourly":{"time":["2026-12-15T13:00","2026-12-15T14:00","2026-12-15T15:00","2026-12-15T16:00","2026-12-15T17:00","2026-12-15T18:00","2026-12-15T19:00","2026-12-15T20:00"],
                "temperature_2m":[7.0,7.3,7.1,6.5,6.0,5.2,4.8,4.1],"weather_code":[3,61,61,63,3,2,1,0]},
      "daily":{"temperature_2m_max":[8.1,9.0],"temperature_2m_min":[3.2,2.5]}}"#;

    #[test]
    fn parses_current_today_and_the_next_hours() {
        let state = parse(BODY, &config(), 42).ok();
        let state = state.as_ref();
        assert_eq!(
            state.map(|s| s.current.description.as_str()),
            Some("Light rain")
        );
        assert_eq!(state.map(|s| s.current.humidity), Some(88));
        assert_eq!(state.map(|s| (s.today.max, s.today.min)), Some((8.1, 3.2)));
        assert_eq!(
            state.map(|s| s.hours.iter().map(|h| h.time.as_str()).collect::<Vec<_>>()),
            Some(vec!["14:00", "15:00", "16:00", "17:00", "18:00", "19:00"]),
            "hours start at the current hour"
        );
        assert_eq!(state.map(|s| s.unit.as_str()), Some("C"));
    }

    #[test]
    fn rejects_errors_and_malformed_forecasts() {
        assert!(
            parse(
                r#"{"error":true,"reason":"Latitude out of range"}"#,
                &config(),
                0
            )
            .is_err()
        );
        assert!(parse("not json", &config(), 0).is_err());
        assert!(
            parse(
                &BODY.replace("\"weather_code\":61,", "\"weather_code\":-1,"),
                &config(),
                0
            )
            .is_err()
        );
    }

    #[test]
    fn url_carries_only_the_configured_coordinates_and_unit() {
        let mut c = config();
        c.unit = Unit::Fahrenheit;
        let url = url(&c);
        assert!(url.contains("latitude=51.5000&longitude=-0.1200"));
        assert!(url.contains("temperature_unit=fahrenheit"));
    }

    #[test]
    fn config_rejects_out_of_range_coordinates() {
        let dir = std::env::temp_dir().join(format!("hearth-weather-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("weather.json");
        let _ = std::fs::write(&path, r#"{"latitude":91,"longitude":0}"#);
        assert!(load_config(&path).is_err());
        let _ = std::fs::write(
            &path,
            r#"{"latitude":10,"longitude":20,"unit":"fahrenheit"}"#,
        );
        assert_eq!(
            load_config(&path).ok().map(|c| c.unit),
            Some(Unit::Fahrenheit)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
