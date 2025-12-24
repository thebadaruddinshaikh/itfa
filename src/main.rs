use dashmap::DashMap;
use osmpbf::{Element, ElementReader};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub mod utils {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TileCoord {
        pub z: u8,
        pub x: u32,
        pub y: u32,
    }

    #[derive(Debug, Clone, Copy)]
    pub struct TilePoint {
        pub z: u8,
        pub x: u32,
        pub y: u32,
        pub lx: i16,
        pub ly: i16,
    }

    impl TilePoint {
        pub fn lat_lon_to_tile(lat: f64, lon: f64, z: u8) -> Self {
            // Clamp latitude (Web Mercator limit)
            let lat = lat.clamp(-85.05112878, 85.05112878);

            let lat_rad = lat.to_radians();

            // World coordinates [0, 1]
            let x = (lon + 180.0) / 360.0;
            let y = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI) / 2.0;

            let n = 1u32 << z; // 2^z

            // Tile coordinates
            let tile_x = (x * n as f64).floor() as u32;
            let tile_y = (y * n as f64).floor() as u32;

            // Local tile coordinates (0..4096)
            let tile_size = 4096.0;

            let lx = ((x * n as f64 - tile_x as f64) * tile_size) as i16;
            let ly = ((y * n as f64 - tile_y as f64) * tile_size) as i16;

            TilePoint {
                z,
                x: tile_x,
                y: tile_y,
                lx,
                ly,
            }
        }

        pub fn coord(&self) -> TileCoord {
            TileCoord {
                z: self.z,
                x: self.x,
                y: self.y,
            }
        }
    }

    impl TileCoord {
        pub fn to_path(&self, base_dir: &str) -> String {
            format!("{}/{}/{}/{}.tile", base_dir, self.z, self.x, self.y)
        }
    }
}

/// Compact node storage: 8 bytes per node instead of ~48 bytes
/// Stores lat/lon as i32 with 7 decimal places of precision (~1cm)
#[derive(Debug, Clone, Copy)]
struct CompactCoord {
    lat: i32, // lat * 10_000_000
    lon: i32, // lon * 10_000_000
}

impl CompactCoord {
    fn new(lat: f64, lon: f64) -> Self {
        Self {
            lat: (lat * 10_000_000.0) as i32,
            lon: (lon * 10_000_000.0) as i32,
        }
    }

    fn lat(&self) -> f64 {
        self.lat as f64 / 10_000_000.0
    }

    fn lon(&self) -> f64 {
        self.lon as f64 / 10_000_000.0
    }
}

/// Tile data that will be written to disk
#[derive(Debug, Default)]
struct TileData {
    /// Nodes: [(local_x, local_y, tags)]
    nodes: Vec<(i16, i16, Vec<(String, String)>)>,
    /// Ways: [Vec of (local_x, local_y) points, tags]
    ways: Vec<(Vec<(i16, i16)>, Vec<(String, String)>)>,
}

fn main() {
    let pbf_path = "africa-251220.osm.pbf";
    let output_dir = "tiles";
    let zoom_level: u8 = 8; // Lower zoom = fewer tiles, faster processing
    let db_path = "nodes.db"; // Temporary SQLite database

    // Set rayon thread count (optional - uses all cores by default)
    println!("=== OSM PBF to Tiles Preprocessor ===\n");
    println!("Input: {}", pbf_path);
    println!("Output: {}/", output_dir);
    println!("Zoom level: {}", zoom_level);
    println!("Node cache: {} (disk-based)", db_path);
    println!("Threads: {} (parallel processing enabled)", rayon::current_num_threads());
    println!();

    println!("💾 Using disk-based node storage - no RAM limit!\n");

    // Step 1: First pass - Index all node coordinates to SQLite
    println!("Pass 1: Indexing node coordinates to disk...");
    let start = std::time::Instant::now();
    index_nodes_to_db(pbf_path, db_path);
    println!(
        "  Indexing complete in {:.1}s\n",
        start.elapsed().as_secs_f64()
    );

    // Step 2: Second pass - Build tiles
    println!("Pass 2: Building tiles at zoom level {}...", zoom_level);
    let start = std::time::Instant::now();
    let tiles = build_tiles_from_db(pbf_path, db_path, zoom_level);
    println!(
        "  Generated {} tiles in {:.1}s\n",
        tiles.len(),
        start.elapsed().as_secs_f64()
    );

    // Step 3: Write tiles to disk
    println!("Pass 3: Writing tiles to disk...");
    let start = std::time::Instant::now();
    write_tiles(&tiles, output_dir);
    println!(
        "  Done! Tiles written to '{}/' in {:.1}s\n",
        output_dir,
        start.elapsed().as_secs_f64()
    );

    // Clean up database
    println!("Cleaning up temporary database...");
    let _ = fs::remove_file(db_path);

    // Print stats
    print_stats(&tiles);
}

/// First pass: Index nodes to SQLite database (disk-based storage)
fn index_nodes_to_db(pbf_path: &str, db_path: &str) {
    // Remove old database if it exists
    let _ = fs::remove_file(db_path);

    let conn = Connection::open(db_path).expect("failed to create database");
    
    // Create table with index
    conn.execute(
        "CREATE TABLE nodes (
            id INTEGER PRIMARY KEY,
            lat INTEGER NOT NULL,
            lon INTEGER NOT NULL
        )",
        [],
    ).expect("failed to create table");

    // Wrap connection in Arc<Mutex> for thread-safe access
    let conn = Arc::new(Mutex::new(conn));
    
    let file = File::open(pbf_path).expect("failed to open file");
    let reader = ElementReader::new(file);
    let count = AtomicU64::new(0);

    // Batch size for bulk inserts
    const BATCH_SIZE: usize = 100_000;
    let batch: Arc<Mutex<Vec<(i64, i32, i32)>>> = Arc::new(Mutex::new(Vec::with_capacity(BATCH_SIZE)));

    reader
        .par_map_reduce(
            |element| {
                let (node_id, coord) = match element {
                    Element::Node(node) => {
                        (node.id(), CompactCoord::new(node.lat(), node.lon()))
                    }
                    Element::DenseNode(node) => {
                        (node.id(), CompactCoord::new(node.lat(), node.lon()))
                    }
                    _ => return,
                };

                let mut batch = batch.lock().unwrap();
                batch.push((node_id, coord.lat, coord.lon));

                // Flush batch when full
                if batch.len() >= BATCH_SIZE {
                    let to_insert = std::mem::replace(&mut *batch, Vec::with_capacity(BATCH_SIZE));
                    drop(batch);
                    
                    let conn = conn.clone();
                    rayon::spawn(move || {
                        flush_batch(&conn, to_insert);
                    });
                } else {
                    let c = count.load(Ordering::Relaxed);
                    if c % 100_000_000 == 0 && c > 0 {
                        println!("  ... indexed {} million nodes", c / 1_000_000);
                    }
                }
            },
            || (),
            |_, _| (),
        )
        .expect("error reading pbf");

    // Flush remaining batch
    let remaining = batch.lock().unwrap().drain(..).collect::<Vec<_>>();
    let remaining_count = remaining.len() as u64;
    if !remaining.is_empty() {
        flush_batch(&conn, remaining);
        count.fetch_add(remaining_count, Ordering::Relaxed);
    }

    println!("  ... indexed {} million nodes total", count.load(Ordering::Relaxed) / 1_000_000);
    
    // Create index for faster lookups
    println!("  Creating database index...");
    conn.lock().unwrap()
        .execute("CREATE INDEX IF NOT EXISTS idx_nodes_id ON nodes(id)", [])
        .expect("failed to create index");
}

fn flush_batch(conn: &Arc<Mutex<Connection>>, batch: Vec<(i64, i32, i32)>) {
    let mut conn = conn.lock().unwrap();
    let tx = conn.transaction().expect("failed to start transaction");
    
    {
        let mut stmt = tx.prepare_cached("INSERT OR REPLACE INTO nodes (id, lat, lon) VALUES (?, ?, ?)")
            .expect("failed to prepare statement");
        
        for (id, lat, lon) in batch.iter() {
            stmt.execute([id, &(*lat as i64), &(*lon as i64)])
                .expect("failed to insert node");
        }
    }
    
    tx.commit().expect("failed to commit transaction");
}

/// OLD MEMORY-BASED FUNCTION - Kept for reference but not used
fn _index_nodes_compact_unused(pbf_path: &str) -> DashMap<i64, CompactCoord> {
    let file = File::open(pbf_path).expect("failed to open file");
    let reader = ElementReader::new(file);

    // Use DashMap for lock-free concurrent inserts
    let node_coords: DashMap<i64, CompactCoord> = DashMap::new();
    let count = AtomicU64::new(0);

    // Use par_map_reduce for parallel processing across all CPU cores
    reader
        .par_map_reduce(
            |element| {
                match element {
                    Element::Node(node) => {
                        node_coords.insert(node.id(), CompactCoord::new(node.lat(), node.lon()));
                        let c = count.fetch_add(1, Ordering::Relaxed);
                        if c % 100_000_000 == 0 && c > 0 {
                            println!("  ... indexed {} million nodes", c / 1_000_000);
                        }
                    }
                    Element::DenseNode(node) => {
                        node_coords.insert(node.id(), CompactCoord::new(node.lat(), node.lon()));
                        let c = count.fetch_add(1, Ordering::Relaxed);
                        if c % 100_000_000 == 0 && c > 0 {
                            println!("  ... indexed {} million nodes", c / 1_000_000);
                        }
                    }
                    _ => {}
                }
            },
            || (),
            |_, _| (),
        )
        .expect("error reading pbf");

    println!("  ... indexed {} million nodes total", count.load(Ordering::Relaxed) / 1_000_000);
    node_coords
}

/// Second pass: Process all elements and assign to tiles using database
fn build_tiles_from_db(
    pbf_path: &str,
    db_path: &str,
    zoom: u8,
) -> HashMap<utils::TileCoord, TileData> {
    use utils::TilePoint;

    let conn = Connection::open(db_path).expect("failed to open database");
    let conn = Arc::new(Mutex::new(conn));

    let file = File::open(pbf_path).expect("failed to open file");
    let reader = ElementReader::new(file);

    // Use DashMap for concurrent tile building
    let tiles: DashMap<utils::TileCoord, TileData> = DashMap::new();
    let way_count = AtomicU64::new(0);
    let node_count = AtomicU64::new(0);

    reader
        .par_map_reduce(
            |element| {
                match element {
                    // Process nodes with tags (POIs)
                    Element::Node(node) => {
                        let tags: Vec<(String, String)> = node
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();

                        // Only include nodes with tags (POIs)
                        if !tags.is_empty() {
                            let tp = TilePoint::lat_lon_to_tile(node.lat(), node.lon(), zoom);
                            tiles.entry(tp.coord()).or_default().nodes.push((tp.lx, tp.ly, tags));
                            node_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Element::DenseNode(node) => {
                        let tags: Vec<(String, String)> = node
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();

                        if !tags.is_empty() {
                            let tp = TilePoint::lat_lon_to_tile(node.lat(), node.lon(), zoom);
                            tiles.entry(tp.coord()).or_default().nodes.push((tp.lx, tp.ly, tags));
                            node_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    // Process ways (roads, buildings, etc.)
                    Element::Way(way) => {
                        let tags: Vec<(String, String)> = way
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();

                        // Skip ways without tags
                        if tags.is_empty() {
                            return;
                        }

                        // Resolve way nodes from database
                        let node_ids: Vec<i64> = way.refs().collect();
                        let points = lookup_nodes_from_db(&conn, &node_ids);

                        if points.is_empty() {
                            return;
                        }

                        // Find all tiles this way touches
                        let mut way_tiles: HashMap<utils::TileCoord, Vec<(i16, i16)>> = HashMap::new();

                        for (lat, lon) in &points {
                            let tp = TilePoint::lat_lon_to_tile(*lat, *lon, zoom);
                            way_tiles
                                .entry(tp.coord())
                                .or_default()
                                .push((tp.lx, tp.ly));
                        }

                        // Add way to each tile it touches
                        for (coord, local_points) in way_tiles {
                            tiles.entry(coord).or_default().ways.push((local_points, tags.clone()));
                        }

                        let wc = way_count.fetch_add(1, Ordering::Relaxed);
                        if wc % 10_000_000 == 0 && wc > 0 {
                            println!("  ... processed {} million ways", wc / 1_000_000);
                        }
                    }
                    Element::Relation(_) => {
                        // Relations are more complex - skip for now
                    }
                }
            },
            || (),
            |_, _| (),
        )
        .expect("error reading pbf");

    println!(
        "  ... {} POI nodes, {} ways processed",
        node_count.load(Ordering::Relaxed),
        way_count.load(Ordering::Relaxed)
    );

    // Convert DashMap to HashMap for output
    tiles.into_iter().collect()
}

fn lookup_nodes_from_db(conn: &Arc<Mutex<Connection>>, node_ids: &[i64]) -> Vec<(f64, f64)> {
    let conn = conn.lock().unwrap();
    let mut points = Vec::with_capacity(node_ids.len());

    let mut stmt = conn
        .prepare_cached("SELECT lat, lon FROM nodes WHERE id = ?")
        .expect("failed to prepare statement");

    for node_id in node_ids {
        if let Ok(Some((lat, lon))) = stmt
            .query_row([node_id], |row| {
                let lat: i32 = row.get(0)?;
                let lon: i32 = row.get(1)?;
                Ok((lat, lon))
            })
            .optional()
        {
            points.push((lat as f64 / 10_000_000.0, lon as f64 / 10_000_000.0));
        }
    }

    points
}

/// OLD MEMORY-BASED FUNCTION
fn _build_tiles_unused(
    pbf_path: &str,
    node_coords: &DashMap<i64, CompactCoord>,
    zoom: u8,
) -> HashMap<utils::TileCoord, TileData> {
    use utils::TilePoint;

    let file = File::open(pbf_path).expect("failed to open file");
    let reader = ElementReader::new(file);

    // Use DashMap for concurrent tile building
    let tiles: DashMap<utils::TileCoord, TileData> = DashMap::new();
    let way_count = AtomicU64::new(0);
    let node_count = AtomicU64::new(0);

    reader
        .par_map_reduce(
            |element| {
                match element {
                    // Process nodes with tags (POIs)
                    Element::Node(node) => {
                        let tags: Vec<(String, String)> = node
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();

                        // Only include nodes with tags (POIs)
                        if !tags.is_empty() {
                            let tp = TilePoint::lat_lon_to_tile(node.lat(), node.lon(), zoom);
                            tiles.entry(tp.coord()).or_default().nodes.push((tp.lx, tp.ly, tags));
                            node_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Element::DenseNode(node) => {
                        let tags: Vec<(String, String)> = node
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();

                        if !tags.is_empty() {
                            let tp = TilePoint::lat_lon_to_tile(node.lat(), node.lon(), zoom);
                            tiles.entry(tp.coord()).or_default().nodes.push((tp.lx, tp.ly, tags));
                            node_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    // Process ways (roads, buildings, etc.)
                    Element::Way(way) => {
                        let tags: Vec<(String, String)> = way
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();

                        // Skip ways without tags
                        if tags.is_empty() {
                            return;
                        }

                        // Resolve way nodes to coordinates
                        let points: Vec<(f64, f64)> = way
                            .refs()
                            .filter_map(|node_id| {
                                node_coords.get(&node_id).map(|nc| (nc.lat(), nc.lon()))
                            })
                            .collect();

                        if points.is_empty() {
                            return;
                        }

                        // Find all tiles this way touches
                        let mut way_tiles: HashMap<utils::TileCoord, Vec<(i16, i16)>> = HashMap::new();

                        for (lat, lon) in &points {
                            let tp = TilePoint::lat_lon_to_tile(*lat, *lon, zoom);
                            way_tiles
                                .entry(tp.coord())
                                .or_default()
                                .push((tp.lx, tp.ly));
                        }

                        // Add way to each tile it touches
                        for (coord, local_points) in way_tiles {
                            tiles.entry(coord).or_default().ways.push((local_points, tags.clone()));
                        }

                        let wc = way_count.fetch_add(1, Ordering::Relaxed);
                        if wc % 25_000_000 == 0 && wc > 0 {
                            println!("  ... processed {} million ways", wc / 1_000_000);
                        }
                    }
                    Element::Relation(_) => {
                        // Relations are more complex - skip for now
                    }
                }
            },
            || (),
            |_, _| (),
        )
        .expect("error reading pbf");

    println!(
        "  ... {} POI nodes, {} ways processed",
        node_count.load(Ordering::Relaxed),
        way_count.load(Ordering::Relaxed)
    );

    // Convert DashMap to HashMap for output
    tiles.into_iter().collect()
}

/// Write tiles to disk in a simple text format (parallel)
fn write_tiles(tiles: &HashMap<utils::TileCoord, TileData>, output_dir: &str) {
    // Clean output directory
    let _ = fs::remove_dir_all(output_dir);

    // First, create all necessary directories (must be sequential)
    let dirs: std::collections::HashSet<_> = tiles
        .keys()
        .map(|coord| {
            let path = coord.to_path(output_dir);
            Path::new(&path).parent().unwrap().to_path_buf()
        })
        .collect();

    for dir in &dirs {
        fs::create_dir_all(dir).expect("failed to create tile directory");
    }

    let written = AtomicU64::new(0);

    // Write tiles in parallel
    tiles.par_iter().for_each(|(coord, data)| {
        let path = coord.to_path(output_dir);

        // Write tile data
        let file = File::create(&path).expect("failed to create tile file");
        let mut writer = BufWriter::new(file);

        // Simple text format - you can change this to binary/protobuf later
        writeln!(writer, "# Tile {}/{}/{}", coord.z, coord.x, coord.y).unwrap();
        writeln!(writer, "# Nodes: {}", data.nodes.len()).unwrap();
        writeln!(writer, "# Ways: {}", data.ways.len()).unwrap();

        // Write nodes
        for (lx, ly, tags) in &data.nodes {
            let tags_str: String = tags
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join("|");
            writeln!(writer, "N {} {} {}", lx, ly, tags_str).unwrap();
        }

        // Write ways
        for (points, tags) in &data.ways {
            let points_str: String = points
                .iter()
                .map(|(x, y)| format!("{},{}", x, y))
                .collect::<Vec<_>>()
                .join(" ");
            let tags_str: String = tags
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join("|");
            writeln!(writer, "W {} | {}", points_str, tags_str).unwrap();
        }

        let w = written.fetch_add(1, Ordering::Relaxed);
        if w % 5_000 == 0 && w > 0 {
            println!("  ... written {} tiles", w);
        }
    });
}

fn print_stats(tiles: &HashMap<utils::TileCoord, TileData>) {
    let total_nodes: usize = tiles.values().map(|t| t.nodes.len()).sum();
    let total_ways: usize = tiles.values().map(|t| t.ways.len()).sum();

    let max_nodes = tiles.values().map(|t| t.nodes.len()).max().unwrap_or(0);
    let max_ways = tiles.values().map(|t| t.ways.len()).max().unwrap_or(0);

    let avg_nodes = if tiles.is_empty() { 0 } else { total_nodes / tiles.len() };
    let avg_ways = if tiles.is_empty() { 0 } else { total_ways / tiles.len() };

    println!("=== Statistics ===");
    println!("Total tiles: {}", tiles.len());
    println!("Total POI nodes: {}", total_nodes);
    println!("Total ways: {}", total_ways);
    println!("Max nodes in a tile: {}", max_nodes);
    println!("Max ways in a tile: {}", max_ways);
    println!("Avg nodes per tile: {}", avg_nodes);
    println!("Avg ways per tile: {}", avg_ways);
}
