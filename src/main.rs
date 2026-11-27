use std::sync::Arc;
use std::{
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};

use eframe::egui::{
    self, Align2, Color32, ColorImage, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect,
    TextureHandle, TextureOptions, Vec2, vec2,
};
use serde::Deserialize;

const INTENSITY_COLORS: &[(&str, &str)] = &[
    ("1", "#ffffff"),
    ("2", "#3dbde4"),
    ("3", "#2146ee"),
    ("4", "#ffed85"),
    ("5-", "#ffdb3c"),
    ("5+", "#ffbb00"),
    ("6-", "#d10000"),
    ("6+", "#8b0000"),
    ("7", "#600074"),
];
const API_URL: &str = "https://api.wolfx.jp/jma_eqlist.json";
const DETAIL_API_URL: &str = "https://api.wolfx.jp/jma_earthquake_detail.json";
const MAP_WIDTH: usize = 310;
const MAP_HEIGHT: usize = 290;
const MAP_ANTIALIAS_SCALE: usize = 3;
const MIN_VISIBLE_RING_AREA: f64 = 2.0;
const SUBDIVISION_BORDER_THICKNESS: usize = 1;
const PREFECTURE_BORDER_THICKNESS: usize = 3;

#[derive(Debug, Deserialize)]
struct Data {
    #[serde(rename = "EventID")]
    event_id: String,
    time: String,
    #[serde(rename = "shindo")]
    max_intensity: String,
    #[serde(rename = "location")]
    epicenter: String,
    magnitude: String,
    depth: String,
}

#[derive(Debug, Deserialize)]
struct DetailResponse {
    events: Vec<DetailEvent>,
}

#[derive(Debug, Deserialize)]
struct DetailEvent {
    #[serde(rename = "eventId")]
    event_id: String,
    hypocenters: Vec<Hypocenter>,
    reports: Vec<DetailReport>,
}

#[derive(Debug, Deserialize)]
struct Hypocenter {
    latitude: f64,
    longitude: f64,
}

#[derive(Debug, Deserialize)]
struct DetailReport {
    observation: Option<Observation>,
}

#[derive(Debug, Deserialize)]
struct Observation {
    areas: Vec<ObservedArea>,
}

#[derive(Debug, Deserialize)]
struct ObservedArea {
    code: String,
    #[serde(rename = "int")]
    intensity: String,
}

struct MapRegion {
    code: String,
    rings: Vec<Vec<[f64; 2]>>,
    anchor: bool,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct EdgeKey {
    first: (i64, i64),
    second: (i64, i64),
}

struct SharedEdgeInfo {
    count: usize,
    first_prefecture: u16,
    crosses_prefecture: bool,
}

struct AreaMarker {
    position: Pos2,
    icon_key: String,
}

struct MapView {
    image: ColorImage,
    hypocenter: Pos2,
    areas: Vec<AreaMarker>,
    center_icon: ColorImage,
    icons: HashMap<String, ColorImage>,
}

async fn get_json(url: &str) -> Result<String, reqwest::Error> {
    reqwest::get(url).await?.error_for_status()?.text().await
}

fn parse_earthquake_data(json_str: &str, target_key: &str) -> Result<Data, String> {
    let mut json: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("JSONパースエラー: {}", e))?;
    let object = json
        .as_object_mut()
        .ok_or_else(|| "JSONパースエラー: ルートがオブジェクトではありません".to_owned())?;
    let data = object
        .remove(target_key)
        .ok_or_else(|| format!("キー '{}' が見つかりませんでした", target_key))?;

    serde_json::from_value(data).map_err(|e| format!("地震データのパースエラー: {}", e))
}

fn format_time(time: &str) -> Result<String, String> {
    let (date, clock) = time
        .split_once(' ')
        .ok_or_else(|| format!("時刻の形式が不正です: {}", time))?;
    let day = date
        .rsplit('/')
        .next()
        .ok_or_else(|| format!("日付の形式が不正です: {}", date))?
        .parse::<u32>()
        .map_err(|e| format!("日付の形式が不正です: {}", e))?;
    let mut time_parts = clock.split(':');
    let hour = time_parts
        .next()
        .ok_or_else(|| format!("時刻の形式が不正です: {}", clock))?
        .parse::<u32>()
        .map_err(|e| format!("時刻の形式が不正です: {}", e))?;
    let minute = time_parts
        .next()
        .ok_or_else(|| format!("時刻の形式が不正です: {}", clock))?
        .parse::<u32>()
        .map_err(|e| format!("時刻の形式が不正です: {}", e))?;

    if !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return Err(format!("時刻の値が範囲外です: {}", time));
    }

    Ok(format!("{}日{:02}時{:02}分ごろ", day, hour, minute))
}

fn format_depth(depth: &str) -> Result<String, String> {
    let kilometers = depth
        .strip_suffix("km")
        .ok_or_else(|| format!("深さの形式が不正です: {}", depth))?
        .parse::<u32>()
        .map_err(|e| format!("深さの形式が不正です: {}", e))?;

    if kilometers == 0 {
        Ok("ごく浅い".to_owned())
    } else {
        Ok(format!("約{}km", kilometers))
    }
}

fn parse_detail_event(json_str: &str, event_id: &str) -> Result<DetailEvent, String> {
    let response: DetailResponse =
        serde_json::from_str(json_str).map_err(|e| format!("詳細JSONパースエラー: {}", e))?;
    response
        .events
        .into_iter()
        .find(|event| event.event_id == event_id)
        .ok_or_else(|| format!("eventId '{}' の地震が詳細APIにありません", event_id))
}

fn build_map_view(event: &DetailEvent) -> Result<MapView, String> {
    let observation = event
        .reports
        .iter()
        .find_map(|report| report.observation.as_ref())
        .ok_or_else(|| format!("eventId '{}' に震度観測データがありません", event.event_id))?;
    let mut area_intensities = HashMap::new();
    let mut observed_intensities = HashMap::new();
    for area in &observation.areas {
        let rank = intensity_rank(&area.intensity).unwrap_or(0);
        area_intensities.insert(area.code.clone(), area.intensity.clone());
        if rank > 0 {
            observed_intensities.insert(area.code.clone(), area.intensity.clone());
        }
    }
    if area_intensities.is_empty() {
        return Err("震度の地域データがありません".to_owned());
    }
    let zoom_codes: HashMap<_, _> = if observed_intensities.is_empty() {
        area_intensities
            .keys()
            .map(|code| (code.clone(), ()))
            .collect()
    } else {
        observed_intensities
            .keys()
            .map(|code| (code.clone(), ()))
            .collect()
    };

    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
    let regions = read_map_regions(&assets, &zoom_codes)?;
    let centroids = read_area_centroids(&assets, &area_intensities)?;
    let hypocenter = event
        .hypocenters
        .first()
        .ok_or_else(|| format!("eventId '{}' に震源座標がありません", event.event_id))?;

    let mut icons = HashMap::new();
    for intensity in area_intensities.values() {
        let filename = area_icon_filename(intensity);
        if !icons.contains_key(filename) {
            icons.insert(filename.to_owned(), load_icon(&assets, filename)?);
        }
    }
    let center_icon = load_icon(&assets, "icon_Cneter.png")?;

    render_map(
        regions,
        centroids,
        hypocenter,
        area_intensities,
        icons,
        center_icon,
    )
}

fn intensity_rank(intensity: &str) -> Option<u8> {
    match intensity {
        "1" => Some(1),
        "2" => Some(2),
        "3" => Some(3),
        "4" => Some(4),
        "5-" | "5弱" => Some(5),
        "5+" | "5強" => Some(6),
        "6-" | "6弱" => Some(7),
        "6+" | "6強" => Some(8),
        "7" => Some(9),
        "不明" | "不詳" | "unknown" | "-" | "" => Some(0),
        _ => None,
    }
}

fn area_icon_filename(intensity: &str) -> &str {
    match intensity {
        "1" => "icon_1.png",
        "2" => "icon_2.png",
        "3" => "icon_3.png",
        "4" => "icon_4.png",
        "5-" | "5弱" => "icon_5-.png",
        "5+" | "5強" => "icon_5+.png",
        "6-" | "6弱" => "icon_6-.png",
        "6+" | "6強" => "icon_6+.png",
        "7" => "icon_7.png",
        _ => "icon_none.png",
    }
}

fn load_icon(assets: &PathBuf, filename: &str) -> Result<ColorImage, String> {
    let path = assets.join(filename);
    let decoded = image::open(&path)
        .map_err(|e| format!("{}を読み込めません: {}", path.display(), e))?
        .to_rgba8();
    let resized = image::imageops::resize(&decoded, 16, 16, image::imageops::FilterType::Lanczos3);
    Ok(ColorImage::from_rgba_unmultiplied(
        [16, 16],
        resized.as_raw(),
    ))
}

fn read_area_centroids(
    assets: &PathBuf,
    intensities: &HashMap<String, String>,
) -> Result<HashMap<String, [f64; 2]>, String> {
    let csv_path = assets.join("jma_area_centroid.csv");
    let csv = fs::read_to_string(&csv_path)
        .map_err(|e| format!("{}を読み込めません: {}", csv_path.display(), e))?;
    let mut centroids = HashMap::new();

    for line in csv.lines() {
        let line = line.trim_start_matches('\u{feff}');
        let columns: Vec<_> = line.split(',').collect();
        if columns.len() < 4 || !intensities.contains_key(columns[0].trim()) {
            continue;
        }
        let latitude = columns[2]
            .trim()
            .parse::<f64>()
            .map_err(|e| format!("地域重心の緯度が不正です: {}", e))?;
        let longitude = columns[3]
            .trim()
            .parse::<f64>()
            .map_err(|e| format!("地域重心の経度が不正です: {}", e))?;
        centroids.insert(columns[0].trim().to_owned(), [longitude, latitude]);
    }

    for code in intensities.keys() {
        if !centroids.contains_key(code) {
            return Err(format!("地域コード '{}' の重心座標がありません", code));
        }
    }
    Ok(centroids)
}

fn read_map_regions(
    assets: &PathBuf,
    zoom_codes: &HashMap<String, ()>,
) -> Result<Vec<MapRegion>, String> {
    let dbf_path = assets.join("地震情報_細分区域.dbf");
    let dbf = fs::read(&dbf_path)
        .map_err(|e| format!("{}を読み込めません: {}", dbf_path.display(), e))?;
    if dbf.len() < 32 {
        return Err("区域DBFのヘッダーが不正です".to_owned());
    }
    let record_count = u32::from_le_bytes(dbf[4..8].try_into().unwrap()) as usize;
    let header_length = u16::from_le_bytes(dbf[8..10].try_into().unwrap()) as usize;
    let record_length = u16::from_le_bytes(dbf[10..12].try_into().unwrap()) as usize;
    if header_length > dbf.len() || record_length < 4 {
        return Err("区域DBFのレコード形式が不正です".to_owned());
    }

    let codes: Vec<String> = (0..record_count)
        .map(|index| {
            let start = header_length + index * record_length;
            let end = start + record_length;
            if end > dbf.len() {
                return Err("区域DBFのレコードが途中で終わっています".to_owned());
            }
            std::str::from_utf8(&dbf[start + 1..start + 4])
                .map(str::trim)
                .map(str::to_owned)
                .map_err(|e| format!("区域DBFのコードがUTF-8ではありません: {}", e))
        })
        .collect::<Result<_, _>>()?;
    let shp_path = assets.join("地震情報_細分区域.shp");
    let mut shp = fs::File::open(&shp_path)
        .map_err(|e| format!("{}を開けません: {}", shp_path.display(), e))?;
    shp.seek(SeekFrom::Start(100))
        .map_err(|e| format!("SHPを読み込めません: {}", e))?;
    let mut regions = Vec::new();
    let mut found_zoom_codes = HashMap::new();
    for index in 0..record_count {
        let mut record_header = [0; 8];
        shp.read_exact(&mut record_header)
            .map_err(|e| format!("SHPの{}番目のレコードを読めません: {}", index, e))?;
        let content_length = u32::from_be_bytes(record_header[4..8].try_into().unwrap()) as u64;
        let content_length = content_length
            .checked_mul(2)
            .ok_or_else(|| "SHPレコードの長さが不正です".to_owned())?;

        if !zoom_codes.contains_key(&codes[index]) {
            shp.seek(SeekFrom::Current(content_length as i64))
                .map_err(|e| format!("SHPを読み飛ばせません: {}", e))?;
            continue;
        }
        let content_size = usize::try_from(content_length)
            .map_err(|e| format!("SHPレコードのサイズが大きすぎます: {}", e))?;
        let mut content = vec![0; content_size];
        shp.read_exact(&mut content)
            .map_err(|e| format!("SHP地域 '{}' の形状を読めません: {}", codes[index], e))?;
        let rings = parse_polygon_record(&content)?;
        let code = codes[index].clone();
        found_zoom_codes.insert(code.clone(), ());
        regions.push(MapRegion {
            code: code.clone(),
            rings,
            anchor: true,
        });
    }

    for code in zoom_codes.keys() {
        if !found_zoom_codes.contains_key(code) {
            return Err(format!("地域コード '{}' の地図形状がありません", code));
        }
    }

    let anchor_points = regions
        .iter()
        .flat_map(|region| region.rings.iter().flatten());
    let min_longitude = anchor_points
        .clone()
        .map(|point| point[0])
        .fold(f64::INFINITY, f64::min);
    let max_longitude = anchor_points
        .clone()
        .map(|point| point[0])
        .fold(f64::NEG_INFINITY, f64::max);
    let min_latitude = anchor_points
        .clone()
        .map(|point| point[1])
        .fold(f64::INFINITY, f64::min);
    let max_latitude = anchor_points
        .map(|point| point[1])
        .fold(f64::NEG_INFINITY, f64::max);
    let padding_longitude = ((max_longitude - min_longitude) * 0.2).max(0.05);
    let padding_latitude = ((max_latitude - min_latitude) * 0.2).max(0.05);
    let crop_bounds = [
        min_longitude - padding_longitude,
        min_latitude - padding_latitude,
        max_longitude + padding_longitude,
        max_latitude + padding_latitude,
    ];

    let mut shp = fs::File::open(&shp_path)
        .map_err(|e| format!("{}を開けません: {}", shp_path.display(), e))?;
    shp.seek(SeekFrom::Start(100))
        .map_err(|e| format!("SHPを読み込めません: {}", e))?;
    for (index, code) in codes.iter().enumerate() {
        let mut record_header = [0; 8];
        shp.read_exact(&mut record_header)
            .map_err(|e| format!("SHPの{}番目のレコードを読めません: {}", index, e))?;
        let content_length = u32::from_be_bytes(record_header[4..8].try_into().unwrap()) as u64 * 2;
        if content_length < 36 {
            shp.seek(SeekFrom::Current(content_length as i64))
                .map_err(|e| format!("SHPを読み飛ばせません: {}", e))?;
            continue;
        }

        let mut prefix = [0; 36];
        shp.read_exact(&mut prefix)
            .map_err(|e| format!("SHPの{}番目の範囲を読めません: {}", index, e))?;
        let shape_type = u32::from_le_bytes(prefix[0..4].try_into().unwrap());
        let bbox = [
            f64::from_le_bytes(prefix[4..12].try_into().unwrap()),
            f64::from_le_bytes(prefix[12..20].try_into().unwrap()),
            f64::from_le_bytes(prefix[20..28].try_into().unwrap()),
            f64::from_le_bytes(prefix[28..36].try_into().unwrap()),
        ];
        let intersects = bbox[0] <= crop_bounds[2]
            && bbox[2] >= crop_bounds[0]
            && bbox[1] <= crop_bounds[3]
            && bbox[3] >= crop_bounds[1];
        if (shape_type != 5 && shape_type != 15) || (!intersects && !zoom_codes.contains_key(code))
        {
            shp.seek(SeekFrom::Current((content_length - 36) as i64))
                .map_err(|e| format!("SHPを読み飛ばせません: {}", e))?;
            continue;
        }

        let content_size = usize::try_from(content_length)
            .map_err(|e| format!("SHPレコードのサイズが大きすぎます: {}", e))?;
        let mut content = Vec::with_capacity(content_size);
        content.extend_from_slice(&prefix);
        content.resize(content_size, 0);
        shp.read_exact(&mut content[36..])
            .map_err(|e| format!("SHP地域 '{}' の形状を読めません: {}", code, e))?;
        if found_zoom_codes.contains_key(code) {
            continue;
        }
        let rings = parse_polygon_record(&content)?;
        regions.push(MapRegion {
            code: code.clone(),
            rings,
            anchor: false,
        });
    }

    Ok(regions)
}

fn parse_polygon_record(content: &[u8]) -> Result<Vec<Vec<[f64; 2]>>, String> {
    if content.len() < 44 {
        return Err("SHPポリゴンレコードが短すぎます".to_owned());
    }
    let shape_type = u32::from_le_bytes(content[0..4].try_into().unwrap());
    if shape_type != 5 && shape_type != 15 {
        return Err(format!("未対応のSHP形状タイプです: {}", shape_type));
    }
    let part_count = u32::from_le_bytes(content[36..40].try_into().unwrap()) as usize;
    let point_count = u32::from_le_bytes(content[40..44].try_into().unwrap()) as usize;
    let points_offset = 44usize
        .checked_add(part_count.checked_mul(4).ok_or("SHPのパート数が不正です")?)
        .ok_or("SHPのポイント位置が不正です")?;
    let expected_length = points_offset
        .checked_add(
            point_count
                .checked_mul(16)
                .ok_or("SHPのポイント数が不正です")?,
        )
        .ok_or("SHPレコード長が不正です")?;
    if expected_length > content.len() {
        return Err("SHPポリゴンの座標データが途中で終わっています".to_owned());
    }

    let mut part_starts = Vec::with_capacity(part_count + 1);
    for part in 0..part_count {
        let offset = 44 + part * 4;
        part_starts
            .push(u32::from_le_bytes(content[offset..offset + 4].try_into().unwrap()) as usize);
    }
    if part_starts.first().copied() != Some(0)
        || part_starts.iter().any(|&start| start >= point_count)
    {
        return Err("SHPポリゴンのパート位置が不正です".to_owned());
    }
    part_starts.push(point_count);

    let mut rings = Vec::with_capacity(part_count);
    for part in 0..part_count {
        let mut ring = Vec::new();
        for point_index in part_starts[part]..part_starts[part + 1] {
            let offset = points_offset + point_index * 16;
            let longitude = f64::from_le_bytes(content[offset..offset + 8].try_into().unwrap());
            let latitude = f64::from_le_bytes(content[offset + 8..offset + 16].try_into().unwrap());
            ring.push([longitude, latitude]);
        }
        if ring.len() >= 3 {
            rings.push(ring);
        }
    }
    Ok(rings)
}

fn render_map(
    regions: Vec<MapRegion>,
    centroids: HashMap<String, [f64; 2]>,
    hypocenter: &Hypocenter,
    area_intensities: HashMap<String, String>,
    icons: HashMap<String, ColorImage>,
    center_icon: ColorImage,
) -> Result<MapView, String> {
    let anchor_points: Vec<[f64; 2]> = regions
        .iter()
        .filter(|region| region.anchor)
        .flat_map(|region| region.rings.iter().flatten())
        .copied()
        .collect();
    if anchor_points.is_empty() {
        return Err("地図の表示範囲を決める地域形状がありません".to_owned());
    }
    let mean_latitude =
        anchor_points.iter().map(|point| point[1]).sum::<f64>() / anchor_points.len() as f64;
    let longitude_scale = mean_latitude.to_radians().cos();
    let project = |point: [f64; 2]| [point[0] * longitude_scale, point[1]];

    let mut bounds = Vec::new();
    for point in &anchor_points {
        bounds.push(project(*point));
    }
    for point in centroids.values() {
        bounds.push(project(*point));
    }
    let hypocenter_point = [hypocenter.longitude, hypocenter.latitude];
    bounds.push(project(hypocenter_point));
    let min_x = bounds
        .iter()
        .map(|point| point[0])
        .fold(f64::INFINITY, f64::min);
    let max_x = bounds
        .iter()
        .map(|point| point[0])
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = bounds
        .iter()
        .map(|point| point[1])
        .fold(f64::INFINITY, f64::min);
    let max_y = bounds
        .iter()
        .map(|point| point[1])
        .fold(f64::NEG_INFINITY, f64::max);
    let span_x = (max_x - min_x).max(0.001);
    let span_y = (max_y - min_y).max(0.001);
    let padding_x = (span_x * 0.1).max(0.01);
    let padding_y = (span_y * 0.1).max(0.01);
    let min_x = min_x - padding_x;
    let max_x = max_x + padding_x;
    let min_y = min_y - padding_y;
    let max_y = max_y + padding_y;
    let margin = 7.0;
    let span_x = max_x - min_x;
    let span_y = max_y - min_y;
    let scale = ((MAP_WIDTH as f64 - margin * 2.0) / span_x)
        .min((MAP_HEIGHT as f64 - margin * 2.0) / span_y);
    let to_pixel = |point: [f64; 2]| {
        let point = project(point);
        [
            margin + (point[0] - min_x) * scale,
            margin + (max_y - point[1]) * scale,
        ]
    };

    let render_width = MAP_WIDTH * MAP_ANTIALIAS_SCALE;
    let render_height = MAP_HEIGHT * MAP_ANTIALIAS_SCALE;
    let background = Color32::from_rgb(0, 32, 96);
    let mut rgba = vec![0; render_width * render_height * 4];
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[background.r(), background.g(), background.b(), 255]);
    }

    let land_color = Color32::from_rgb(160, 160, 160);
    for region in &regions {
        let pixel_rings: Vec<Vec<[f64; 2]>> = region
            .rings
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|point| to_pixel(*point))
                    .collect::<Vec<[f64; 2]>>()
            })
            .filter(|ring| ring_is_visible(ring))
            .map(|ring| ring.into_iter().map(scale_point).collect())
            .collect();
        fill_polygon(
            &mut rgba,
            render_width,
            render_height,
            &pixel_rings,
            land_color,
        );
    }

    let shared_edges = collect_shared_edges(&regions, &to_pixel);
    for (edge, info) in shared_edges {
        if info.count < 2 {
            continue;
        }
        let start = [
            edge.first.0 as f64 / 10_000_000.0,
            edge.first.1 as f64 / 10_000_000.0,
        ];
        let end = [
            edge.second.0 as f64 / 10_000_000.0,
            edge.second.1 as f64 / 10_000_000.0,
        ];
        let line_width = if info.crosses_prefecture {
            PREFECTURE_BORDER_THICKNESS
        } else {
            SUBDIVISION_BORDER_THICKNESS
        };
        draw_line(
            &mut rgba,
            render_width,
            render_height,
            scale_point(to_pixel(start)),
            scale_point(to_pixel(end)),
            line_width,
            Color32::from_rgb(75, 85, 100),
        );
    }

    let area_markers = centroids
        .into_iter()
        .map(|(code, point)| AreaMarker {
            position: Pos2::new(to_pixel(point)[0] as f32, to_pixel(point)[1] as f32),
            icon_key: area_icon_filename(&area_intensities[&code]).to_owned(),
        })
        .collect();
    let high_resolution =
        image::RgbaImage::from_raw(render_width as u32, render_height as u32, rgba)
            .ok_or_else(|| "地図画像の生成に失敗しました".to_owned())?;
    let smoothed = image::imageops::resize(
        &high_resolution,
        MAP_WIDTH as u32,
        MAP_HEIGHT as u32,
        image::imageops::FilterType::Lanczos3,
    );
    Ok(MapView {
        image: ColorImage::from_rgba_unmultiplied([MAP_WIDTH, MAP_HEIGHT], smoothed.as_raw()),
        hypocenter: {
            let point = to_pixel(hypocenter_point);
            Pos2::new(point[0] as f32, point[1] as f32)
        },
        areas: area_markers,
        center_icon,
        icons,
    })
}

fn ring_area(ring: &[[f64; 2]]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let twice_area = ring
        .iter()
        .enumerate()
        .map(|(index, point)| {
            let next = ring[(index + 1) % ring.len()];
            point[0] * next[1] - next[0] * point[1]
        })
        .sum::<f64>();
    twice_area.abs() * 0.5
}

fn ring_is_visible(ring: &[[f64; 2]]) -> bool {
    ring_area(ring) >= MIN_VISIBLE_RING_AREA
}

fn fill_polygon(
    rgba: &mut [u8],
    width: usize,
    height: usize,
    rings: &[Vec<[f64; 2]>],
    color: Color32,
) {
    for y in 0..height {
        let scan_y = y as f64 + 0.5;
        let mut intersections = Vec::new();
        for ring in rings {
            for index in 0..ring.len() {
                let [x1, y1] = ring[index];
                let [x2, y2] = ring[(index + 1) % ring.len()];
                if (y1 > scan_y) != (y2 > scan_y) {
                    intersections.push(x1 + (scan_y - y1) * (x2 - x1) / (y2 - y1));
                }
            }
        }
        intersections.sort_by(f64::total_cmp);
        for pair in intersections.chunks_exact(2) {
            let start = (pair[0].ceil() as isize).clamp(0, width as isize) as usize;
            let end = (pair[1].ceil() as isize).clamp(0, width as isize) as usize;
            for x in start..end {
                set_pixel(rgba, width, height, x, y, color);
            }
        }
    }
}

fn scale_point(point: [f64; 2]) -> [f64; 2] {
    [
        point[0] * MAP_ANTIALIAS_SCALE as f64,
        point[1] * MAP_ANTIALIAS_SCALE as f64,
    ]
}

fn collect_shared_edges(
    regions: &[MapRegion],
    to_pixel: &impl Fn([f64; 2]) -> [f64; 2],
) -> HashMap<EdgeKey, SharedEdgeInfo> {
    let mut edges = HashMap::new();
    for region in regions {
        let prefecture = prefecture_group_code(&region.code).unwrap_or(u16::MAX);
        for ring in &region.rings {
            let visible_ring: Vec<_> = ring.iter().map(|point| to_pixel(*point)).collect();
            if !ring_is_visible(&visible_ring) {
                continue;
            }
            for index in 0..ring.len() {
                let edge = make_edge_key(ring[index], ring[(index + 1) % ring.len()]);
                let info = edges.entry(edge).or_insert(SharedEdgeInfo {
                    count: 0,
                    first_prefecture: prefecture,
                    crosses_prefecture: false,
                });
                info.count += 1;
                info.crosses_prefecture |= info.first_prefecture != prefecture;
            }
        }
    }
    edges
}

fn prefecture_group_code(area_code: &str) -> Option<u16> {
    let code = area_code.parse::<u16>().ok()?;
    Some(if (100..200).contains(&code) {
        10
    } else {
        code / 10
    })
}

fn make_edge_key(start: [f64; 2], end: [f64; 2]) -> EdgeKey {
    let quantize = |point: [f64; 2]| {
        (
            (point[0] * 10_000_000.0).round() as i64,
            (point[1] * 10_000_000.0).round() as i64,
        )
    };
    let start = quantize(start);
    let end = quantize(end);
    if start <= end {
        EdgeKey {
            first: start,
            second: end,
        }
    } else {
        EdgeKey {
            first: end,
            second: start,
        }
    }
}

fn draw_line(
    rgba: &mut [u8],
    width: usize,
    height: usize,
    start: [f64; 2],
    end: [f64; 2],
    thickness: usize,
    color: Color32,
) {
    let (mut x0, mut y0) = (start[0].round() as i32, start[1].round() as i32);
    let (x1, y1) = (end[0].round() as i32, end[1].round() as i32);
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    let radius = (thickness / 2) as i32;

    loop {
        for offset_y in -radius..=radius {
            for offset_x in -radius..=radius {
                let x = x0 + offset_x;
                let y = y0 + offset_y;
                if x >= 0 && y >= 0 {
                    set_pixel(rgba, width, height, x as usize, y as usize, color);
                }
            }
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let twice_error = 2 * error;
        if twice_error >= dy {
            error += dy;
            x0 += sx;
        }
        if twice_error <= dx {
            error += dx;
            y0 += sy;
        }
    }
}

fn set_pixel(rgba: &mut [u8], width: usize, height: usize, x: usize, y: usize, color: Color32) {
    if x < width && y < height {
        let offset = (y * width + x) * 4;
        rgba[offset..offset + 4].copy_from_slice(&[color.r(), color.g(), color.b(), 255]);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let json = get_json(API_URL).await?;
    let data = parse_earthquake_data(&json, "No1")?;
    let detail_json = get_json(DETAIL_API_URL).await?;
    let event = parse_detail_event(&detail_json, &data.event_id)?;
    let map_view = build_map_view(&event)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let time = format_time(&data.time)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let depth = format_depth(&data.depth)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let magnitude = format!("M{}", data.magnitude);
    show_earthquake_window(
        &time,
        &data.max_intensity,
        &data.epicenter,
        &magnitude,
        &depth,
        map_view,
    )?;

    Ok(())
}

fn get_intensity_color(target_intensity: &str) -> Option<&'static str> {
    INTENSITY_COLORS
        .iter()
        .find(|&&(intensity, _)| intensity == target_intensity)
        .map(|&(_, color)| color)
}

fn show_earthquake_window(
    time: &str,
    max_intensity: &str,
    epicenter: &str,
    magnitude: &str,
    depth: &str,
    map_view: MapView,
) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([310.0, 400.0])
            .with_maximize_button(false)
            .with_resizable(false),
        ..Default::default()
    };

    eframe::run_native(
        "地震情報",
        options,
        Box::new(move |cc| {
            setup_fonts(&cc.egui_ctx);
            let texture =
                cc.egui_ctx
                    .load_texture("earthquake-map", map_view.image, TextureOptions::LINEAR);
            let icon_textures: HashMap<_, _> = map_view
                .icons
                .into_iter()
                .map(|(key, image)| {
                    (
                        key.clone(),
                        cc.egui_ctx.load_texture(key, image, TextureOptions::LINEAR),
                    )
                })
                .collect();
            let area_markers = map_view
                .areas
                .into_iter()
                .map(|marker| {
                    let icon = icon_textures.get(&marker.icon_key).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("地域アイコン '{}' が読み込まれていません", marker.icon_key),
                        )
                    })?;
                    Ok((marker.position, icon.clone()))
                })
                .collect::<Result<Vec<_>, std::io::Error>>()?;
            let center_icon = cc.egui_ctx.load_texture(
                "earthquake-center",
                map_view.center_icon,
                TextureOptions::LINEAR,
            );
            Ok(Box::new(MyApp {
                time: time.to_owned(),
                max_intensity: max_intensity.to_owned(),
                epicenter: epicenter.to_owned(),
                magnitude: magnitude.to_owned(),
                depth: depth.to_owned(),
                map_texture: texture,
                hypocenter: map_view.hypocenter,
                area_markers,
                center_icon,
            }))
        }),
    )
}

fn contrast_hex(hex: &str) -> &'static str {
    let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
    let (r, g, b) = ((v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF);
    if r * 299 + g * 587 + b * 114 >= 128_000 {
        "#000000"
    } else {
        "#FFFFFF"
    }
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        "noto_sans_jp".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/NotoSansJP-SemiBold.ttf"
        ))),
    );

    if let Ok(bahn_bytes) = std::fs::read("C:\\Windows\\Fonts\\bahnschrift.ttf") {
        let mut bahn_data = FontData::from_owned(bahn_bytes);

        // 先頭の `&` を外し、配列をそのまま渡す
        bahn_data.tweak.coords =
            eframe::egui::epaint::text::VariationCoords::new([("wght", 700.0), ("wdth", 87.0)]);

        fonts
            .font_data
            .insert("bahnschrift".to_owned(), Arc::new(bahn_data));
    }

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "noto_sans_jp".to_owned());

    // 4. Bahnschrift 専用の FontFamily を作成（英数字を優先し、日本語はNotoにフォールバック）
    fonts.families.insert(
        FontFamily::Name("bahnschrift".into()),
        vec!["bahnschrift".to_owned(), "noto_sans_jp".to_owned()],
    );

    ctx.set_fonts(fonts);
}

struct MyApp {
    time: String,
    max_intensity: String,
    epicenter: String,
    magnitude: String,
    depth: String,
    map_texture: TextureHandle,
    hypocenter: Pos2,
    area_markers: Vec<(Pos2, TextureHandle)>,
    center_icon: TextureHandle,
}

impl eframe::App for MyApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame = egui::Frame::NONE.inner_margin(0.0);

        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let painter = ui.painter();

            let backcolor = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(310.0, 400.0));

            painter.rect_filled(backcolor, 0.0, Color32::from_rgb(0, 32, 96));

            let top_field = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(310.0, 110.0));

            painter.rect_filled(top_field, 0.0, Color32::BLACK);

            //最大震度部分
            let max_intensity_color = get_intensity_color(&self.max_intensity).unwrap_or("#CCCCCC");
            let max_color_box: Rect =
                Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(80.0, 110.0));
            painter.rect_filled(
                max_color_box,
                0.0,
                Color32::from_hex(max_intensity_color).unwrap(),
            );

            painter.text(
                Pos2::new(40.0, 20.0),
                Align2::CENTER_CENTER,
                "最大震度",
                FontId::proportional(18.0),
                Color32::from_hex(contrast_hex(max_intensity_color)).unwrap(),
            );

            painter.text(
                Pos2::new(40.0, 79.0),
                Align2::CENTER_CENTER,
                &self.max_intensity,
                FontId::new(72.0, FontFamily::Name("bahnschrift".into())),
                Color32::from_hex(contrast_hex(max_intensity_color)).unwrap(),
            );

            //詳細情報
            let about_back: Rect =
                Rect::from_min_size(Pos2::new(80.0, 0.0), Vec2::new(50.0, 110.0));
            painter.rect_filled(about_back, 0.0, Color32::WHITE);
            let underline_size = vec2(200.0, 2.0);

            //下線01
            let underline_01 = Rect::from_min_size(Pos2::new(130.0, 27.0), underline_size);
            painter.rect_filled(underline_01, 0, Color32::WHITE);
            //下線02
            let underline_02 = Rect::from_min_size(Pos2::new(130.0, 54.0), underline_size);
            painter.rect_filled(underline_02, 0, Color32::WHITE);
            //下線03
            let underline_03 = Rect::from_min_size(Pos2::new(130.0, 81.0), underline_size);
            painter.rect_filled(underline_03, 0, Color32::WHITE);
            //下線04
            let underline_04 = Rect::from_min_size(Pos2::new(130.0, 108.0), underline_size);
            painter.rect_filled(underline_04, 0, Color32::WHITE);

            //詳細情報のテキスト
            //タイトル
            //時刻
            painter.text(
                Pos2::new(105.0, 15.0),
                Align2::CENTER_CENTER,
                "時刻",
                FontId::proportional(17.0),
                Color32::BLACK,
            );

            //震源
            painter.text(
                Pos2::new(105.0, 41.0),
                Align2::CENTER_CENTER,
                "震源",
                FontId::proportional(17.0),
                Color32::BLACK,
            );

            //規模
            painter.text(
                Pos2::new(105.0, 67.0),
                Align2::CENTER_CENTER,
                "規模",
                FontId::proportional(17.0),
                Color32::BLACK,
            );
            //深さ
            painter.text(
                Pos2::new(105.0, 93.0),
                Align2::CENTER_CENTER,
                "深さ",
                FontId::proportional(17.0),
                Color32::BLACK,
            );
            //内容
            //時刻
            painter.text(
                Pos2::new(135.0, 15.0),
                Align2::LEFT_CENTER,
                &self.time,
                FontId::proportional(17.0),
                Color32::WHITE,
            );

            //震源
            painter.text(
                Pos2::new(135.0, 41.0),
                Align2::LEFT_CENTER,
                &self.epicenter,
                FontId::proportional(17.0),
                Color32::WHITE,
            );

            //規模
            painter.text(
                Pos2::new(135.0, 67.0),
                Align2::LEFT_CENTER,
                &self.magnitude,
                FontId::proportional(17.0),
                Color32::WHITE,
            );
            //深さ
            painter.text(
                Pos2::new(135.0, 93.0),
                Align2::LEFT_CENTER,
                &self.depth,
                FontId::proportional(17.0),
                Color32::WHITE,
            );

            let map_rect = Rect::from_min_size(Pos2::new(0.0, 110.0), Vec2::new(310.0, 290.0));
            painter.image(
                self.map_texture.id(),
                map_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );

            for (position, icon) in &self.area_markers {
                let center = map_rect.min + position.to_vec2();
                let icon_rect = Rect::from_center_size(center, Vec2::splat(16.0));
                painter.image(
                    icon.id(),
                    icon_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }

            let epicenter = map_rect.min + self.hypocenter.to_vec2();
            let center_rect = Rect::from_center_size(epicenter, Vec2::splat(16.0));
            painter.image(
                self.center_icon.id(),
                center_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DetailEvent, DetailReport, Hypocenter, Observation, ObservedArea, build_map_view,
        format_depth, format_time, parse_earthquake_data, ring_is_visible,
    };

    #[test]
    fn formats_time_as_day_and_24_hour_clock() {
        assert_eq!(format_time("2026/11/27 04:03").unwrap(), "27日04時03分ごろ");
    }

    #[test]
    fn formats_zero_and_nonzero_depth() {
        assert_eq!(format_depth("0km").unwrap(), "ごく浅い");
        assert_eq!(format_depth("10km").unwrap(), "約10km");
    }

    #[test]
    fn filters_rings_smaller_than_two_display_pixels() {
        let visible_square = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
        let tiny_island = vec![[20.0, 20.0], [21.0, 20.0], [20.0, 20.5]];

        assert!(ring_is_visible(&visible_square));
        assert!(!ring_is_visible(&tiny_island));
    }

    #[test]
    fn keeps_shared_boundaries_but_omits_coastlines() {
        let region = |code: &str, x1: f64, x2: f64| super::MapRegion {
            code: code.to_owned(),
            rings: vec![vec![[x1, 0.0], [x2, 0.0], [x2, 10.0], [x1, 10.0]]],
            anchor: true,
        };
        let regions = vec![
            region("742", 0.0, 10.0),
            region("743", 10.0, 20.0),
            region("750", 20.0, 30.0),
        ];
        let edges = super::collect_shared_edges(&regions, &|point| point);
        let shared_edges: Vec<_> = edges.values().filter(|edge| edge.count > 1).collect();

        assert_eq!(shared_edges.len(), 2);
        assert!(shared_edges.iter().any(|edge| !edge.crosses_prefecture));
        assert!(shared_edges.iter().any(|edge| edge.crosses_prefecture));
    }

    #[test]
    fn parses_earthquake_data_when_response_has_string_metadata() {
        let json = r#"{
            "No1": {
                "EventID": "20261127172343",
                "time": "2026/11/27 17:23",
                "shindo": "2",
                "location": "熊本県",
                "magnitude": "3.3",
                "depth": "10km"
            },
            "metadata": "2514a968ecf4cc3d04220228eebf7b56"
        }"#;

        let data = parse_earthquake_data(json, "No1").expect("地震データをパースできること");
        assert_eq!(data.time, "2026/11/27 17:23");
        assert_eq!(data.max_intensity, "2");
        assert_eq!(data.epicenter, "熊本県");
    }

    #[test]
    fn renders_observed_and_neighboring_areas_with_icons() {
        let event = DetailEvent {
            event_id: "20261127172343".to_owned(),
            hypocenters: vec![Hypocenter {
                latitude: 32.3,
                longitude: 130.5,
            }],
            reports: vec![DetailReport {
                observation: Some(Observation {
                    areas: vec![
                        ObservedArea {
                            code: "743".to_owned(),
                            intensity: "2".to_owned(),
                        },
                        ObservedArea {
                            code: "742".to_owned(),
                            intensity: "不明".to_owned(),
                        },
                    ],
                }),
            }],
        };

        let map = build_map_view(&event).expect("地図データを生成できること");
        assert_eq!(map.image.size, [310, 290]);
        assert_eq!(map.areas.len(), 2);
        assert_eq!(map.center_icon.size, [16, 16]);
        assert!(map.icons.values().all(|icon| icon.size == [16, 16]));
        assert!(map.icons.contains_key("icon_none.png"));
        assert!(
            map.image
                .pixels
                .iter()
                .any(|pixel| { *pixel == eframe::egui::Color32::from_rgb(0, 32, 96) }),
            "ocean should use the dark blue background"
        );
        assert!(
            map.image.pixels.iter().all(|pixel| {
                *pixel != eframe::egui::Color32::from_rgb(240, 244, 246)
                    && *pixel != eframe::egui::Color32::from_rgb(61, 189, 228)
            }),
            "land should not be color-coded by intensity or observation status"
        );
        assert!(
            map.image
                .pixels
                .iter()
                .any(|pixel| { *pixel == eframe::egui::Color32::from_rgb(160, 160, 160) }),
            "land should have a uniform gray fill"
        );
    }
}
