# Map transition saves

WhaleTracker submits map-end saves through the same FIFO and local fallback
as gameplay writes. Shutdown retains the synchronous escape path. Online,
round and final player snapshots pack complete tuples into 4096-byte SQL
buffers. Flush the last batch before the log marker, even for partial batches.
The Rust validator checks each row. A lost acknowledgment retains the queue
prefix with its original event IDs. Initial player loads wait asynchronously
for pending saves, with a five-second timeout.

Set sm_whaletracker_rust_port in each instance's server config, not the shared
cfg/sourcemod/whaletracker.cfg. Remove any generated port assignment there.
Host port 27016 defaults to 28018; other hosts default to 28017. Keep both
listeners on the same database with separate journals.

Only the cache owner rebuilds rankings. The default round debounce is 3000 ms.
Finalization uses the greater of that and WT_POINTS_CACHE_MAP_DEBOUNCE_MS
(default 12000 ms). WT_POINTS_CACHE_MAX_WAIT_MS (default 30000 ms) still
bounds coalescing. The delay affects ranking publication, not log persistence.

The wire format is unchanged. For upgrades, prefer activating the backend
before the plugin so all tuples are validated server-side. Before a planned
service restart, pause admissions with sm_wt_outlet_drain 1 on each instance
and check sm_wt_outlet_status for no queued or in-flight writes. After restart
verify hello=1 and resume with sm_wt_outlet_drain 0. Do not hot-unload a
plugin with pending writes.
