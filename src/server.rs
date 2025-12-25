use axum::{
    extract::Path,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use std::net::SocketAddr;
use tower_http::cors::{Any, CorsLayer};

const TILES_DIR: &str = "tiles";

#[tokio::main]
async fn main() {
    println!("🗺️  ITFA Tile Server");
    println!("====================\n");

    // Check if tiles directory exists
    if !std::path::Path::new(TILES_DIR).exists() {
        eprintln!("❌ Error: '{}' directory not found!", TILES_DIR);
        eprintln!("   Run `cargo run --release` first to generate tiles.");
        std::process::exit(1);
    }

    // Count tiles
    let tile_count = count_tiles(TILES_DIR);
    println!("📁 Found {} tiles in '{}/'\n", tile_count, TILES_DIR);

    // CORS layer - allow any origin for development
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    // Build routes
    let app = Router::new()
        .route("/", get(map_viewer))
        .route("/api", get(index))
        .route("/tiles/{z}/{x}/{y}", get(serve_tile))
        .route("/health", get(health))
        .layer(cors);

    let addr = SocketAddr::from(([0, 0, 0, 0], 3000));
    println!("🚀 Server running at http://localhost:3000");
    println!("   Tile endpoint: http://localhost:3000/tiles/{{z}}/{{x}}/{{y}}");
    println!("\n   Example: http://localhost:3000/tiles/8/176/120\n");
    println!("Press Ctrl+C to stop.\n");

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

/// Serve a tile by z/x/y coordinates
async fn serve_tile(Path((z, x, y)): Path<(u8, u32, u32)>) -> Response {
    let tile_path = format!("{}/{}/{}/{}.tile", TILES_DIR, z, x, y);

    match tokio::fs::read_to_string(&tile_path).await {
        Ok(content) => {
            // Parse the tile content and return as JSON for easier frontend consumption
            let tile_json = parse_tile_to_json(&content);
            
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    // Disable caching during development
                    (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
                ],
                tile_json,
            )
                .into_response()
        }
        Err(_) => {
            // Return empty tile for missing tiles (ocean, etc.)
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
                ],
                r#"{"nodes":[],"ways":[]}"#.to_string(),
            )
                .into_response()
        }
    }
}

/// Parse the text tile format to JSON
fn parse_tile_to_json(content: &str) -> String {
    let mut nodes: Vec<serde_json::Value> = Vec::new();
    let mut ways: Vec<serde_json::Value> = Vec::new();

    for line in content.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }

        if line.starts_with("N ") {
            // Parse node: N lx ly tag1=val1|tag2=val2
            let parts: Vec<&str> = line[2..].splitn(3, ' ').collect();
            if parts.len() >= 2 {
                let lx: i16 = parts[0].parse().unwrap_or(0);
                let ly: i16 = parts[1].parse().unwrap_or(0);
                let tags = if parts.len() > 2 {
                    parse_tags(parts[2])
                } else {
                    serde_json::Map::new()
                };

                nodes.push(serde_json::json!({
                    "x": lx,
                    "y": ly,
                    "tags": tags
                }));
            }
        } else if line.starts_with("W ") {
            // Parse way: W x1,y1 x2,y2 ... | tag1=val1|tag2=val2
            if let Some((points_str, tags_str)) = line[2..].split_once(" | ") {
                let points: Vec<serde_json::Value> = points_str
                    .split_whitespace()
                    .filter_map(|p| {
                        let coords: Vec<&str> = p.split(',').collect();
                        if coords.len() == 2 {
                            let x: i16 = coords[0].parse().unwrap_or(0);
                            let y: i16 = coords[1].parse().unwrap_or(0);
                            Some(serde_json::json!([x, y]))
                        } else {
                            None
                        }
                    })
                    .collect();

                let tags = parse_tags(tags_str);

                ways.push(serde_json::json!({
                    "points": points,
                    "tags": tags
                }));
            }
        }
    }

    serde_json::json!({
        "nodes": nodes,
        "ways": ways
    })
    .to_string()
}

/// Parse tag string "key1=val1|key2=val2" to JSON object
fn parse_tags(tags_str: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    for tag in tags_str.split('|') {
        if let Some((k, v)) = tag.split_once('=') {
            map.insert(k.to_string(), serde_json::Value::String(v.to_string()));
        }
    }
    map
}

/// Index page with API info
async fn index() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html")],
        r#"<!DOCTYPE html>
<html>
<head><title>ITFA Tile Server</title></head>
<body>
<h1>🗺️ ITFA Tile Server</h1>
<h2>API Endpoints</h2>
<ul>
    <li><code>GET /tiles/{z}/{x}/{y}</code> - Get tile data as JSON</li>
    <li><code>GET /health</code> - Health check</li>
</ul>
<h2>Tile JSON Format</h2>
<pre>
{
  "nodes": [
    { "x": 1234, "y": 2345, "tags": { "amenity": "restaurant", "name": "Joe's" } }
  ],
  "ways": [
    { "points": [[100,200], [300,400]], "tags": { "highway": "primary" } }
  ]
}
</pre>
<p>Coordinates (x, y) are local tile coordinates in range 0-4096.</p>
</body>
</html>"#,
    )
}

/// Health check endpoint
async fn health() -> impl IntoResponse {
    (StatusCode::OK, "OK")
}

/// Full map viewer
async fn map_viewer() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html")],
        MAP_VIEWER_HTML,
    )
}

const MAP_VIEWER_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>ITFA Map Viewer</title>
    <style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        body { font-family: system-ui, sans-serif; background: #1a1a2e; color: #eee; }
        
        #map {
            width: 100vw;
            height: 100vh;
            background: #0f0f23;
            cursor: grab;
            overflow: hidden;
            position: relative;
        }
        
        #map:active { cursor: grabbing; }
        
        canvas {
            position: absolute;
            top: 0;
            left: 0;
        }
        
        #info {
            position: fixed;
            top: 10px;
            left: 10px;
            background: rgba(0,0,0,0.8);
            padding: 15px;
            border-radius: 8px;
            font-size: 14px;
            z-index: 100;
        }
        
        #info h3 { margin-bottom: 10px; color: #4ecdc4; }
        #info p { margin: 5px 0; }
        #info small { color: #888; }
        
        #zoom-controls {
            position: fixed;
            bottom: 20px;
            right: 20px;
            display: flex;
            flex-direction: column;
            gap: 5px;
            z-index: 100;
        }
        
        #zoom-controls button {
            width: 40px;
            height: 40px;
            font-size: 20px;
            border: none;
            border-radius: 4px;
            background: rgba(0,0,0,0.8);
            color: #fff;
            cursor: pointer;
        }
        
        #zoom-controls button:hover {
            background: rgba(50,50,50,0.9);
        }
    </style>
</head>
<body>
    <div id="map">
        <canvas id="canvas"></canvas>
    </div>
    
    <div id="info">
        <h3>🗺️ ITFA Map</h3>
        <p>Zoom Level: <span id="zoomLevel">8</span></p>
        <p>Center: <span id="center">-</span></p>
        <p>Tiles loaded: <span id="tiles">0</span></p>
        <p>Features: <span id="features">0</span></p>
        <p><small>Drag to pan • Scroll to zoom</small></p>
    </div>
    
    <div id="zoom-controls">
        <button id="zoomIn">+</button>
        <button id="zoomOut">−</button>
    </div>

    <script>
        const TILE_SIZE = 512;       // Display size of tiles
        const EXTENT = 4096;         // Internal tile coordinate system
        const MIN_ZOOM = 4;
        const MAX_ZOOM = 10;

        // View state using Web Mercator coordinates [0, 1]
        // This allows seamless zoom level transitions
        let centerLon = 134.0;   // Australia longitude
        let centerLat = -25.0;   // Australia latitude
        let zoom = 8;            // Current tile zoom level

        const canvas = document.getElementById('canvas');
        const ctx = canvas.getContext('2d');
        
        const tileCache = new Map();
        const loadingTiles = new Set();
        let totalFeatures = 0;

        // Convert lat/lon to tile coordinates at a given zoom
        function latLonToTile(lat, lon, z) {
            const n = 1 << z;
            const x = ((lon + 180) / 360) * n;
            const latRad = lat * Math.PI / 180;
            const y = (1 - Math.log(Math.tan(latRad) + 1 / Math.cos(latRad)) / Math.PI) / 2 * n;
            return { x, y };
        }

        // Convert tile coordinates to lat/lon
        function tileToLatLon(x, y, z) {
            const n = 1 << z;
            const lon = x / n * 360 - 180;
            const latRad = Math.atan(Math.sinh(Math.PI * (1 - 2 * y / n)));
            const lat = latRad * 180 / Math.PI;
            return { lat, lon };
        }
        
        function resize() {
            canvas.width = window.innerWidth;
            canvas.height = window.innerHeight;
            render();
        }
        window.addEventListener('resize', resize);
        resize();

        async function fetchTile(z, x, y) {
            const key = `${z}/${x}/${y}`;
            
            if (tileCache.has(key)) return tileCache.get(key);
            if (loadingTiles.has(key)) return null;
            
            loadingTiles.add(key);
            
            try {
                const response = await fetch(`/tiles/${z}/${x}/${y}`);
                const data = await response.json();
                console.log(`Fetched tile ${key}: ${data.nodes?.length || 0} nodes, ${data.ways?.length || 0} ways`);
                tileCache.set(key, data);
                loadingTiles.delete(key);
                document.getElementById('tiles').textContent = tileCache.size;
                render();
                return data;
            } catch (e) {
                console.error(`Error fetching tile ${key}:`, e);
                const empty = { nodes: [], ways: [] };
                tileCache.set(key, empty);
                loadingTiles.delete(key);
                return empty;
            }
        }
        
        // Clear cache for a specific zoom level
        function clearCacheForZoom(z) {
            const keysToDelete = [];
            for (const key of tileCache.keys()) {
                if (key.startsWith(`${z}/`)) {
                    keysToDelete.push(key);
                }
            }
            keysToDelete.forEach(k => tileCache.delete(k));
            console.log(`Cleared ${keysToDelete.length} cached tiles for zoom ${z}`);
        }

        function render() {
            ctx.fillStyle = '#0a0a1a';
            ctx.fillRect(0, 0, canvas.width, canvas.height);
            
            // Get center in tile coordinates for current zoom
            const center = latLonToTile(centerLat, centerLon, zoom);
            
            // Debug: log center tile
            console.log(`Zoom: ${zoom}, Center tile: (${center.x.toFixed(2)}, ${center.y.toFixed(2)})`);
            
            // Calculate visible tile range
            const tilesVisibleX = Math.ceil(canvas.width / TILE_SIZE) + 2;
            const tilesVisibleY = Math.ceil(canvas.height / TILE_SIZE) + 2;
            
            const startTileX = Math.floor(center.x - tilesVisibleX / 2);
            const startTileY = Math.floor(center.y - tilesVisibleY / 2);
            
            const maxTile = 1 << zoom;
            totalFeatures = 0;
            
            // Debug: log tile range
            console.log(`Tile range: X=${startTileX} to ${startTileX + tilesVisibleX}, Y=${startTileY} to ${startTileY + tilesVisibleY}, Max=${maxTile}`);
            
            // Update UI
            document.getElementById('zoomLevel').textContent = zoom;
            document.getElementById('center').textContent = `${centerLat.toFixed(4)}°, ${centerLon.toFixed(4)}°`;
            
            for (let tx = 0; tx < tilesVisibleX; tx++) {
                for (let ty = 0; ty < tilesVisibleY; ty++) {
                    const tileX = startTileX + tx;
                    const tileY = startTileY + ty;
                    
                    if (tileX < 0 || tileX >= maxTile || tileY < 0 || tileY >= maxTile) continue;
                    
                    // Screen position
                    const screenX = canvas.width / 2 + (tileX - center.x) * TILE_SIZE;
                    const screenY = canvas.height / 2 + (tileY - center.y) * TILE_SIZE;
                    
                    // Skip if off-screen
                    if (screenX + TILE_SIZE < 0 || screenX > canvas.width ||
                        screenY + TILE_SIZE < 0 || screenY > canvas.height) continue;
                    
                    // Tile border
                    ctx.strokeStyle = '#1a1a3a';
                    ctx.lineWidth = 1;
                    ctx.strokeRect(screenX, screenY, TILE_SIZE, TILE_SIZE);
                    
                    // Tile label
                    ctx.fillStyle = '#333';
                    ctx.font = '10px monospace';
                    ctx.fillText(`z${zoom} ${tileX},${tileY}`, screenX + 5, screenY + 15);
                    
                    // Fetch and draw tile at current zoom level
                    const key = `${zoom}/${tileX}/${tileY}`;
                    if (tileCache.has(key)) {
                        drawTile(tileCache.get(key), screenX, screenY, TILE_SIZE);
                    } else {
                        fetchTile(zoom, tileX, tileY);
                    }
                }
            }
            
            document.getElementById('features').textContent = totalFeatures;
        }

        function drawTile(data, screenX, screenY, tileSize) {
            const tileScale = tileSize / EXTENT;
            
            // Draw ways
            for (const way of data.ways) {
                if (!way.points || way.points.length < 2) continue;
                
                // Skip degenerate ways where all points are the same (common at low zoom)
                const [firstX, firstY] = way.points[0];
                let hasVariation = false;
                for (let i = 1; i < way.points.length; i++) {
                    if (way.points[i][0] !== firstX || way.points[i][1] !== firstY) {
                        hasVariation = true;
                        break;
                    }
                }
                if (!hasVariation) continue;
                
                totalFeatures++;
                
                ctx.beginPath();
                
                const hw = way.tags.highway;
                const building = way.tags.building;
                const waterway = way.tags.waterway;
                const natural = way.tags.natural;
                const landuse = way.tags.landuse;
                
                if (hw) {
                    ctx.strokeStyle = hw === 'motorway' || hw === 'trunk' ? '#e63946' :
                                     hw === 'primary' ? '#f4a261' :
                                     hw === 'secondary' ? '#e9c46a' : '#666';
                    ctx.lineWidth = hw === 'motorway' ? 3 : hw === 'primary' ? 2 : 1;
                } else if (building) {
                    ctx.strokeStyle = '#8b5a2b';
                    ctx.fillStyle = 'rgba(139, 90, 43, 0.4)';
                    ctx.lineWidth = 1;
                } else if (waterway || natural === 'water') {
                    ctx.strokeStyle = '#4cc9f0';
                    ctx.lineWidth = waterway ? 2 : 1;
                } else if (natural === 'coastline') {
                    ctx.strokeStyle = '#2a9d8f';
                    ctx.lineWidth = 2;
                } else if (landuse) {
                    ctx.strokeStyle = '#2d6a4f';
                    ctx.lineWidth = 1;
                } else {
                    ctx.strokeStyle = '#444';
                    ctx.lineWidth = 0.5;
                }
                
                const [fx, fy] = way.points[0];
                ctx.moveTo(screenX + fx * tileScale, screenY + fy * tileScale);
                
                for (let i = 1; i < way.points.length; i++) {
                    const [x, y] = way.points[i];
                    ctx.lineTo(screenX + x * tileScale, screenY + y * tileScale);
                }
                
                ctx.stroke();
                if (building) ctx.fill();
            }
            
            // Draw nodes
            for (const node of data.nodes) {
                totalFeatures++;
                const x = screenX + node.x * tileScale;
                const y = screenY + node.y * tileScale;
                
                let color = '#fff';
                let size = 2;
                
                if (node.tags.place) {
                    color = '#ffd166'; size = 5;
                } else if (node.tags.amenity) {
                    color = '#4ecdc4'; size = 3;
                } else if (node.tags.shop) {
                    color = '#ff6b6b'; size = 3;
                } else if (node.tags.natural) {
                    color = '#95d5b2'; size = 2;
                }
                
                ctx.fillStyle = color;
                ctx.beginPath();
                ctx.arc(x, y, size, 0, Math.PI * 2);
                ctx.fill();
            }
        }

        // Zoom in/out by changing tile zoom level
        function changeZoom(delta, mouseX, mouseY) {
            const newZoom = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, zoom + delta));
            if (newZoom === zoom) return;
            
            // Clear ALL cached tiles to force re-fetch (fixes stale cache issues)
            tileCache.clear();
            loadingTiles.clear();
            
            const oldZoom = zoom;
            zoom = newZoom;
            
            console.log(`Zoom changed: ${oldZoom} -> ${zoom}, cache cleared`);
            console.log(`Center lat/lon: ${centerLat}, ${centerLon}`);
            
            render();
        }

        // Mouse wheel zoom
        canvas.addEventListener('wheel', (e) => {
            e.preventDefault();
            const delta = e.deltaY < 0 ? 1 : -1;
            changeZoom(delta, e.clientX, e.clientY);
        }, { passive: false });

        // Zoom buttons
        document.getElementById('zoomIn').addEventListener('click', () => {
            changeZoom(1, canvas.width / 2, canvas.height / 2);
        });
        
        document.getElementById('zoomOut').addEventListener('click', () => {
            changeZoom(-1, canvas.width / 2, canvas.height / 2);
        });

        // Pan
        let dragging = false;
        let lastX, lastY;

        canvas.addEventListener('mousedown', (e) => {
            dragging = true;
            lastX = e.clientX;
            lastY = e.clientY;
            canvas.style.cursor = 'grabbing';
        });

        canvas.addEventListener('mousemove', (e) => {
            if (!dragging) return;
            const dx = e.clientX - lastX;
            const dy = e.clientY - lastY;
            
            // Convert screen delta to lat/lon delta
            const center = latLonToTile(centerLat, centerLon, zoom);
            const newCenterTileX = center.x - dx / TILE_SIZE;
            const newCenterTileY = center.y - dy / TILE_SIZE;
            const newLatLon = tileToLatLon(newCenterTileX, newCenterTileY, zoom);
            
            centerLat = newLatLon.lat;
            centerLon = newLatLon.lon;
            
            lastX = e.clientX;
            lastY = e.clientY;
            render();
        });

        canvas.addEventListener('mouseup', () => {
            dragging = false;
            canvas.style.cursor = 'grab';
        });

        canvas.addEventListener('mouseleave', () => {
            dragging = false;
            canvas.style.cursor = 'grab';
        });

        // Touch support for mobile
        let lastTouchDist = 0;
        
        canvas.addEventListener('touchstart', (e) => {
            if (e.touches.length === 1) {
                dragging = true;
                lastX = e.touches[0].clientX;
                lastY = e.touches[0].clientY;
            } else if (e.touches.length === 2) {
                lastTouchDist = Math.hypot(
                    e.touches[0].clientX - e.touches[1].clientX,
                    e.touches[0].clientY - e.touches[1].clientY
                );
            }
            e.preventDefault();
        }, { passive: false });
        
        canvas.addEventListener('touchmove', (e) => {
            if (e.touches.length === 1 && dragging) {
                const dx = e.touches[0].clientX - lastX;
                const dy = e.touches[0].clientY - lastY;
                
                const center = latLonToTile(centerLat, centerLon, zoom);
                const newCenterTileX = center.x - dx / TILE_SIZE;
                const newCenterTileY = center.y - dy / TILE_SIZE;
                const newLatLon = tileToLatLon(newCenterTileX, newCenterTileY, zoom);
                
                centerLat = newLatLon.lat;
                centerLon = newLatLon.lon;
                
                lastX = e.touches[0].clientX;
                lastY = e.touches[0].clientY;
                render();
            } else if (e.touches.length === 2) {
                const dist = Math.hypot(
                    e.touches[0].clientX - e.touches[1].clientX,
                    e.touches[0].clientY - e.touches[1].clientY
                );
                if (lastTouchDist > 0 && Math.abs(dist - lastTouchDist) > 30) {
                    const midX = (e.touches[0].clientX + e.touches[1].clientX) / 2;
                    const midY = (e.touches[0].clientY + e.touches[1].clientY) / 2;
                    changeZoom(dist > lastTouchDist ? 1 : -1, midX, midY);
                    lastTouchDist = dist;
                }
            }
            e.preventDefault();
        }, { passive: false });
        
        canvas.addEventListener('touchend', () => {
            dragging = false;
            lastTouchDist = 0;
        });

        render();
        console.log('🗺️ ITFA Map - scroll to change zoom levels (4-10)');
    </script>
</body>
</html>"##;

/// Count tiles in directory
fn count_tiles(dir: &str) -> usize {
    walkdir(dir)
}

fn walkdir(dir: &str) -> usize {
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                count += walkdir(path.to_str().unwrap_or(""));
            } else if path.extension().map_or(false, |e| e == "tile") {
                count += 1;
            }
        }
    }
    count
}
