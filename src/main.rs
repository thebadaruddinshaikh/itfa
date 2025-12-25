use dashmap::DashMap;
use osmpbf::{Element, ElementReader};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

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
    let pbf_path = "australia-oceania-251223.osm.pbf";
    let output_dir = "tiles";
    // Generate multiple zoom levels for proper zooming
    let zoom_levels: Vec<u8> = vec![4, 5, 6, 7, 8, 9, 10];

    // Set rayon thread count (optional - uses all cores by default)
    println!("=== OSM PBF to Tiles Preprocessor ===\n");
    println!("Input: {}", pbf_path);
    println!("Output: {}/", output_dir);
    println!("Zoom levels: {:?}", zoom_levels);
    println!("Threads: {} (parallel processing enabled)", rayon::current_num_threads());
    println!();

    // Check available memory and warn user
    println!("⚠️  Warning: This will use ~15-20GB of RAM for node indexing.");
    println!("   Processing with parallel I/O...\n");

    // Clean output directory once at the start
    println!("Cleaning output directory...");
    let _ = fs::remove_dir_all(output_dir);
    fs::create_dir_all(output_dir).expect("failed to create output directory");

    // Step 1: First pass - Index all node coordinates (memory-optimized)
    println!("Pass 1: Indexing node coordinates...");
    let start = std::time::Instant::now();
    let node_coords = index_nodes_compact(pbf_path);
    println!(
        "  Indexed {} nodes in {:.1}s\n",
        node_coords.len(),
        start.elapsed().as_secs_f64()
    );

    // Estimate memory usage
    let mem_mb = (node_coords.len() * 16) / (1024 * 1024); // ~16 bytes per entry
    println!("  Estimated memory usage: ~{} MB\n", mem_mb);

    // Step 2 & 3: Build and write tiles for each zoom level
    for zoom_level in &zoom_levels {
        println!("=== Zoom Level {} ===", zoom_level);
        
        // Build tiles
        println!("  Building tiles...");
        let start = std::time::Instant::now();
        let tiles = build_tiles(pbf_path, &node_coords, *zoom_level);
        println!(
            "  Generated {} tiles in {:.1}s",
            tiles.len(),
            start.elapsed().as_secs_f64()
        );

        // Write tiles to disk
        println!("  Writing tiles to disk...");
        let start = std::time::Instant::now();
        write_tiles(&tiles, output_dir);
        println!(
            "  Done in {:.1}s\n",
            start.elapsed().as_secs_f64()
        );
        
        // Print stats for this zoom level
        let total_nodes: usize = tiles.values().map(|t| t.nodes.len()).sum();
        let total_ways: usize = tiles.values().map(|t| t.ways.len()).sum();
        println!("  Stats: {} tiles, {} nodes, {} ways\n", tiles.len(), total_nodes, total_ways);
    }

    println!("=== All zoom levels complete! ===");
}

/// First pass: Build a compact map of node_id -> (lat, lon) using parallel processing
fn index_nodes_compact(pbf_path: &str) -> DashMap<i64, CompactCoord> {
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

/// Check if a node (POI) should be included at this zoom level
fn should_include_node(tags: &[(String, String)], zoom: u8) -> bool {
    // Helper to get tag value
    let get_tag = |key: &str| -> Option<&str> {
        tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    };

    // Places - filter by type and zoom
    if let Some(place) = get_tag("place") {
        return match place {
            "continent" | "country" | "state" => true,
            "city" => zoom >= 4,
            "town" => zoom >= 6,
            "village" => zoom >= 8,
            "suburb" | "neighbourhood" | "hamlet" => zoom >= 9,
            "locality" | "isolated_dwelling" => zoom >= 10,
            _ => zoom >= 8,
        };
    }

    // Natural features
    if let Some(natural) = get_tag("natural") {
        return match natural {
            "peak" | "volcano" => zoom >= 6,
            "bay" | "strait" | "cape" => zoom >= 5,
            "beach" | "cliff" | "reef" => zoom >= 8,
            _ => zoom >= 9,
        };
    }

    // Amenities - only at higher zoom
    if get_tag("amenity").is_some() {
        return zoom >= 9;
    }

    // Shops - only at high zoom
    if get_tag("shop").is_some() {
        return zoom >= 10;
    }

    // Tourism
    if let Some(tourism) = get_tag("tourism") {
        return match tourism {
            "attraction" => zoom >= 7,
            _ => zoom >= 9,
        };
    }

    // Default: include at higher zoom levels
    zoom >= 9
}

/// Check if a way should be included at this zoom level
fn should_include_way(tags: &[(String, String)], zoom: u8) -> bool {
    // Helper to get tag value
    let get_tag = |key: &str| -> Option<&str> {
        tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    };

    // Highways - filter by importance
    if let Some(highway) = get_tag("highway") {
        return match highway {
            "motorway" | "motorway_link" => true,  // Always show
            "trunk" | "trunk_link" => zoom >= 5,
            "primary" | "primary_link" => zoom >= 6,
            "secondary" | "secondary_link" => zoom >= 7,
            "tertiary" | "tertiary_link" => zoom >= 8,
            "residential" | "living_street" => zoom >= 10,
            "service" | "track" | "path" | "footway" | "cycleway" => zoom >= 10,
            _ => zoom >= 9,
        };
    }

    // Natural features (coastlines, water)
    if let Some(natural) = get_tag("natural") {
        return match natural {
            "coastline" => true,  // Always show coastlines
            "water" => zoom >= 5,
            "wood" | "forest" => zoom >= 7,
            "beach" | "wetland" => zoom >= 8,
            _ => zoom >= 8,
        };
    }

    // Waterways
    if let Some(waterway) = get_tag("waterway") {
        return match waterway {
            "river" => zoom >= 5,
            "canal" => zoom >= 7,
            "stream" => zoom >= 9,
            _ => zoom >= 9,
        };
    }

    // Railways
    if let Some(railway) = get_tag("railway") {
        return match railway {
            "rail" => zoom >= 6,
            "subway" | "light_rail" => zoom >= 8,
            _ => zoom >= 9,
        };
    }

    // Boundaries
    if let Some(boundary) = get_tag("boundary") {
        return match boundary {
            "administrative" => {
                // Check admin_level
                if let Some(level) = get_tag("admin_level") {
                    match level {
                        "2" => true,  // Country borders always
                        "3" | "4" => zoom >= 4,  // States/provinces
                        "5" | "6" => zoom >= 6,
                        _ => zoom >= 8,
                    }
                } else {
                    zoom >= 6
                }
            }
            _ => zoom >= 7,
        };
    }

    // Landuse - only at higher zoom
    if get_tag("landuse").is_some() {
        return zoom >= 8;
    }

    // Buildings - only at highest zoom
    if get_tag("building").is_some() {
        return zoom >= 10;
    }

    // Default: include at zoom 8+
    zoom >= 8
}

/// Second pass: Process all elements and assign to tiles (parallel)
fn build_tiles(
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

                        // Only include nodes with tags (POIs) that pass the zoom filter
                        if !tags.is_empty() && should_include_node(&tags, zoom) {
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

                        // Only include nodes that pass the zoom filter
                        if !tags.is_empty() && should_include_node(&tags, zoom) {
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

                        // Skip ways without tags or that don't pass the zoom filter
                        if tags.is_empty() || !should_include_way(&tags, zoom) {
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
    // NOTE: Don't remove the output directory - we're writing multiple zoom levels!
    // Create output directory if it doesn't exist
    let _ = fs::create_dir_all(output_dir);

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
