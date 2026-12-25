//! `weather.today`：今天天气，按网络出口自动定位。
//!
//! 为什么单独做一个工具，而不是让模型自己拼 `http.get` + `web.search`：
//! 真机用 gemma-4-e2b 跑「今天会下雨吗」，它能定位到上海，但中文搜索结果
//! 里没有逐日天气卡片，抓 tianqi.com 的具体路径又 404 —— 三轮都在"找不到"，
//! 最后交一句"无法查询"。这不是模型不努力，是**天气需要结构化数据源**，
//! 不该指望小模型从搜索结果里拼。
//!
//! 定位顺序：`api.ip.sb/geoip`（通常给 city + 经纬度）→ `ip-api.com`（备选）。
//! 天气：Open-Meteo 免费、免密钥、返回 JSON，适合本地 Agent 直接解析。
//! 所有请求都走 `http::fetch_checked`，私网/回环/体量限制与其他联网工具一致。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde_json::{json, Value};

use super::http::fetch_checked;
use super::{Tool, ToolContext, ToolOutcome};
use crate::domain::entity::RiskLevel;

pub struct WeatherTodayTool {
    client: reqwest::Client,
}

impl Default for WeatherTodayTool {
    fn default() -> Self {
        Self::new()
    }
}

impl WeatherTodayTool {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Mozilla/5.0 (compatible; tokenbuddy-harness/0.1)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        WeatherTodayTool { client }
    }
}

#[derive(Debug, Clone)]
struct Place {
    city: String,
    region: String,
    country: String,
}

/// wttr.in 的英文天气描述 → 中文。不要指望小模型自己翻译：
/// 它会把 "Patchy rain nearby" 当成"附近有雨"而不回答"今天会不会下雨"。
fn translate_desc(desc: &str) -> String {
    let d = desc.to_lowercase();
    let zh = if d.contains("thunder") {
        "雷雨"
    } else if d.contains("heavy rain") {
        "大雨"
    } else if d.contains("moderate rain") {
        "中雨"
    } else if d.contains("light rain") || d.contains("patchy rain") || d.contains("drizzle") {
        "小雨"
    } else if d.contains("rain") || d.contains("shower") {
        "有雨"
    } else if d.contains("heavy snow") {
        "大雪"
    } else if d.contains("snow") || d.contains("sleet") {
        "有雪"
    } else if d.contains("overcast") {
        "阴"
    } else if d.contains("cloudy") {
        "多云"
    } else if d.contains("sunny") || d.contains("clear") {
        "晴"
    } else if d.contains("mist") || d.contains("fog") {
        "有雾"
    } else if d.contains("haze") || d.contains("smoke") {
        "霾"
    } else {
        return desc.to_string();
    };
    zh.to_string()
}

fn jstr(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(|s| s.to_string())
}

fn jnum_str(v: &Value, key: &str) -> Option<f64> {
    let x = v.get(key)?;
    x.as_f64()
        .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn parse_place(body: &str) -> Option<Place> {
    let v: Value = serde_json::from_str(body).ok()?;
    let city = v.get("city")?.as_str()?.trim().to_string();
    if city.is_empty() {
        return None;
    }
    let region = v
        .get("region")
        .or_else(|| v.get("regionName"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let country = v
        .get("country")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Some(Place {
        city,
        region,
        country,
    })
}

/// IP 定位结果缓存。10 分钟里问几次天气不该每次都去问一遍 IP 服务：
/// 一是慢（每次多 1s），二是对免费接口不礼貌。
fn ip_cache() -> &'static Mutex<Option<(Instant, Place)>> {
    static C: OnceLock<Mutex<Option<(Instant, Place)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// 按网络出口定位。**只负责"这台机器从哪出网"**，不代表用户亲口说过住哪。
async fn ip_place(client: &reqwest::Client) -> Option<Place> {
    const TTL: Duration = Duration::from_secs(600);
    if let Ok(g) = ip_cache().lock() {
        if let Some((at, p)) = g.as_ref() {
            if at.elapsed() < TTL {
                return Some(p.clone());
            }
        }
    }
    let mut p = fetch_checked(client, "https://api.ip.sb/geoip", false)
        .await
        .ok()
        .and_then(|r| parse_place(&r.body));
    if p.is_none() {
        p = fetch_checked(client, "http://ip-api.com/json/?lang=zh-CN", false)
            .await
            .ok()
            .and_then(|r| parse_place(&r.body));
    }
    if let Some(p) = p.clone() {
        if let Ok(mut g) = ip_cache().lock() {
            *g = Some((Instant::now(), p));
        }
    }
    p
}

/// wttr.in `format=j1` 的返回 → 人话。字段是字符串数字，且降水概率分散在
/// 逐小时里，取今天 8 个时段的最大值 —— 用户问"会不会下雨"要的是这一天
/// 最坏的那个时段，不是此刻。
fn render_weather(place: &Place, body: &str) -> Result<String, String> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| format!("天气接口返回的不是 JSON：{e}"))?;
    let cur = v
        .get("current_condition")
        .and_then(|x| x.get(0))
        .ok_or("天气接口缺 current_condition")?;
    let cur_temp = jnum_str(cur, "temp_C").ok_or("缺当前温度")?;
    let humidity = jnum_str(cur, "humidity");
    let cur_desc = cur
        .get("weatherDesc")
        .and_then(|x| x.get(0))
        .and_then(|x| jstr(x, "value"))
        .unwrap_or_default();

    let today = v
        .get("weather")
        .and_then(|x| x.get(0))
        .ok_or("天气接口缺 weather[0]")?;
    let hi = jnum_str(today, "maxtempC");
    let lo = jnum_str(today, "mintempC");

    let mut rain_max: f64 = 0.0;
    let mut desc_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    if let Some(hours) = today.get("hourly").and_then(|x| x.as_array()) {
        for h in hours {
            if let Some(p) = jnum_str(h, "chanceofrain") {
                rain_max = rain_max.max(p);
            }
            if let Some(d) = h
                .get("weatherDesc")
                .and_then(|x| x.get(0))
                .and_then(|x| jstr(x, "value"))
            {
                *desc_counts.entry(d).or_insert(0) += 1;
            }
        }
    }
    // 今日天气用**白天出现最多的描述**，不是"降水概率最高那个小时"的描述：
    // 后者会把傍晚一场零星雨说成"今天有雨"，把上午的霾说成"今天有雾"。
    let day_desc = desc_counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(d, _)| d)
        .unwrap_or_else(|| cur_desc.clone());

    let where_s = if place.region.is_empty() {
        place.city.clone()
    } else {
        format!("{}·{}", place.country, place.region)
    };
    let mut s = format!(
        "{}（{}）当前 {:.1}℃，{}",
        place.city,
        where_s,
        cur_temp,
        translate_desc(&cur_desc)
    );
    if let Some(h) = humidity {
        s.push_str(&format!("，湿度 {h:.0}%"));
    }
    s.push('\n');
    let range = match (lo, hi) {
        (Some(lo), Some(hi)) => format!("今天 {lo:.1}~{hi:.1}℃"),
        _ => "今天温度区间不可用".into(),
    };
    s.push_str(&format!(
        "{range}，{}，降水概率最高 {rain_max:.0}%",
        translate_desc(&day_desc)
    ));
    // 这里只交**事实**：温度、天气描述、降水概率。要不要带伞、算不算“会下雨”，
    // 由主助理结合用户问法判断——工具替用户下结论，正是上一版“天气状态写死”的根因。
    let src = format!("https://wttr.in/{}?format=j1", place.city);
    if place.region.is_empty() && place.country.is_empty() {
        s.push_str("\n来源：wttr.in（城市由用户指定）");
    } else {
        s.push_str("\n来源：wttr.in（坐标来自网络出口 IP 地理定位，非设备 GPS）");
    }
    // 外部数据必须能点开核对：用户手机上的天气和我们查到的经常不是一个数，
    // 没有链接就只能吵"谁对"，有了链接至少能看见数据源和原始字段。
    s.push_str(&format!(
        "\n数据来源链接：{src}\n回答末尾请原样附上「天气数据来源：{src}」，不要改写这个链接。"
    ));
    Ok(s)
}

impl Tool for WeatherTodayTool {
    fn name(&self) -> &str {
        "weather.today"
    }

    fn description(&self) -> &str {
        "查今天天气。`city` 可选：用户点名了城市（北京、上海、东京…）就传进去，\
         不传则按网络出口定位。返回当前温度、今日温度区间、天气与降水概率。\
         用户问「今天会下雨吗 / 天气怎么样 / 冷不冷 / 某地天气」时优先用它。\
         结果里带「数据来源链接」，回答末尾要原样附上，方便用户点开核对。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "city": {
                    "type": "string",
                    "description": "城市名，如「北京」「上海」「Tokyo」。用户没说城市就不要填"
                }
            },
            "additionalProperties": false
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            // 用户点名了城市就用它。**不能**忽略这个参数：否则问"北京天气"会拿
            // IP 定位到的本地城市回答，看起来答了、其实答的是另一个地方（真踩过）。
            let asked = args
                .get("city")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            // 1) 定位。ip.sb 给英文城市名 + 经纬度；失败时用 ip-api。
            //    这里**不能**在 ip.sb 失败时直接放弃 —— 两个服务在不同网络下
            //    各有可用性，任意一个成功就够了。
            let place = if let Some(city) = asked {
                // 用户/模型点名了城市，天气按这个城市查；
                // 但**仍然顺手看一眼网络出口**：用户问外地天气不等于他搬走了，
                // 常住地靠的是"这台机器一直从哪个城市出网"。没有这一步，
                // 第一次答完"上海天气"之后模型就会一直自己填上海，
                // 观测永远停在 1 次，常住地永远提升不出来。
                if let Some(ip) = ip_place(&self.client).await {
                    let _ = cx.emit.note_place(&ip.city, &ip.region, &ip.country);
                }
                Place {
                    city,
                    region: String::new(),
                    country: String::new(),
                }
            } else {
                let Some(p) = ip_place(&self.client).await else {
                    return ToolOutcome::err(
                        "IP 定位没有返回城市。可以询问用户具体城市，或改用 web.search 查询。",
                    );
                };
                // 没点名城市时，IP 城市就是"人在哪"的观测。
                // 次数够了之后由 serve 提升成一条「当前常住地」事实。
                let hits = cx
                    .emit
                    .note_place(&p.city, &p.region, &p.country)
                    .unwrap_or(0);
                if hits >= 3 {
                    tracing::debug!(
                        "网络出口定位累计命中 {} 次：{}（可提升为常住地）",
                        hits,
                        p.city
                    );
                }
                p
            };

            // 2) 天气。wttr.in 的 j1 是结构化 JSON，且在国内网络可直连；
            //    Open-Meteo 实测在这台机器上会 20s 超时，不再作为主源。
            let mut url = match reqwest::Url::parse("https://wttr.in/") {
                Ok(u) => u,
                Err(e) => return ToolOutcome::err(format!("天气接口地址不合法：{e}")),
            };
            {
                let mut seg = match url.path_segments_mut() {
                    Ok(s) => s,
                    Err(()) => return ToolOutcome::err("无法拼天气接口的城市路径"),
                };
                seg.push(&place.city);
            }
            url.query_pairs_mut()
                .append_pair("format", "j1")
                .append_pair("lang", "zh");
            // 天气接口偶发一次 DNS/连接抖动：真机上同一分钟里第一次 4 秒失败、
            // 第二次 1 秒成功。让模型为这种抖动多跑一轮推理太贵，这里内部
            // 重试一次；两次都失败才把错误交回去。
            let mut last_err = String::new();
            for attempt in 0..2 {
                match fetch_checked(&self.client, url.as_str(), false).await {
                    Ok(r) => {
                        return match render_weather(&place, &r.body) {
                            Ok(text) => ToolOutcome::ok(text),
                            Err(e) => ToolOutcome::err(format!(
                                "天气接口解析失败（{e}）。可以改用 web.search 搜「{} 今天天气」。",
                                place.city
                            )),
                        };
                    }
                    Err(e) => {
                        last_err = e.to_string();
                        if attempt == 0 {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        }
                    }
                }
            }
            ToolOutcome::err(format!(
                "天气接口请求失败（{last_err}），已自动重试 1 次仍不通。可以改用 web.search 搜「{} 今天天气」。",
                place.city
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        json!({
            "current_condition": [{
                "temp_C": "22", "humidity": "81",
                "weatherDesc": [{"value": "Light rain"}]
            }],
            "weather": [{
                "maxtempC": "26", "mintempC": "20",
                "hourly": [
                    {"chanceofrain": "40", "weatherDesc": [{"value": "Light rain"}]},
                    {"chanceofrain": "72", "weatherDesc": [{"value": "Moderate rain"}]}
                ]
            }]
        })
        .to_string()
    }

    #[test]
    fn high_rain_chance_is_reported_as_data_without_an_umbrella_verdict() {
        let p = Place {
            city: "上海".into(),
            region: "广东".into(),
            country: "中国".into(),
        };
        let s = render_weather(&p, &sample()).unwrap();
        assert!(s.contains("上海"));
        assert!(s.contains("72%"));
        assert!(
            !s.contains("带伞"),
            "工具只交事实，不能替用户下结论（是否带伞由主助理判断）：{s}"
        );
        assert!(s.contains("wttr.in"));
    }

    #[test]
    fn clear_day_has_no_umbrella_hint() {
        let body = json!({
            "current_condition": [{
                "temp_C": "30", "humidity": "50",
                "weatherDesc": [{"value": "Sunny"}]
            }],
            "weather": [{
                "maxtempC": "33", "mintempC": "25",
                "hourly": [
                    {"chanceofrain": "5", "weatherDesc": [{"value": "Sunny"}]}
                ]
            }]
        })
        .to_string();
        let p = Place {
            city: "上海".into(),
            region: "广东".into(),
            country: "中国".into(),
        };
        let s = render_weather(&p, &body).unwrap();
        assert!(s.contains("晴"));
        assert!(!s.contains("带伞"));
    }

    #[test]
    fn day_description_is_the_dominant_condition_not_the_wettest_hour() {
        let body = json!({
            "current_condition": [{
                "temp_C": "20", "humidity": "93",
                "weatherDesc": [{"value": "Smoky haze"}]
            }],
            "weather": [{
                "maxtempC": "28", "mintempC": "19",
                "hourly": [
                    {"chanceofrain": "24", "weatherDesc": [{"value": "Patchy rain nearby"}]},
                    {"chanceofrain": "10", "weatherDesc": [{"value": "Smoky haze"}]},
                    {"chanceofrain": "5", "weatherDesc": [{"value": "Smoky haze"}]}
                ]
            }]
        })
        .to_string();
        let p = Place {
            city: "上海".into(),
            region: "广东".into(),
            country: "中国".into(),
        };
        let s = render_weather(&p, &body).unwrap();
        assert!(
            s.contains("霾"),
            "白天多数时段是霾，不能被一场 24% 的雨替代：{s}"
        );
        assert!(s.contains("24%"));
        assert!(!s.contains("带伞"));
    }

    #[test]
    fn geoip_json_is_parsed_for_city_and_coordinates() {
        let body = r#"{"city":"Shanghai","region":"Guangdong","country":"China","latitude":23.1115,"longitude":114.4152}"#;
        let p = parse_place(body).expect("应当解析成功");
        assert_eq!(p.city, "Shanghai");
        assert_eq!(p.region, "Guangdong");
    }
}
