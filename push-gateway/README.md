push-gateway CLI
===

To try things out using the build environment, first prepare a data file for pushing:

```
cat > /tmp/data << EOF
# HELP cloud_edge_wg_secs_since_last_handshake The number of seconds since we last received a Wireguard handshake from a peer.
# TYPE cloud_edge_wg_secs_since_last_handshake gauge
cloud_edge_wg_secs_since_last_handshake{client_pub_key="h/9Aa9yzJOlbbWWsb18xRPqZh7QRkpgqmYnz8Cy="} 1765685748
cloud_edge_wg_secs_since_last_handshake{client_pub_key="s7iFDhrtuudO7XNJP7eM/J6KkQrv4tg8/1Y="} 17
# HELP another Another metric
# TYPE another gauge
another 1
# EOF
EOF
```

Pushes must end with the OpenMetrics `# EOF` marker. Incomplete pushes are rejected without updating the cache.

...then run the program (assuming workspace dir):

```
rm /tmp/push-gateway.sock
RUST_LOG=info cargo run --bin push-gateway -- --push-http-path=/tmp/push-gateway.sock
```

...then, from another terminal, send data to the socket using curl:

```
curl \
  -v \
  --data-binary "@/tmp/data" \
  --unix-socket /tmp/push-gateway.sock \
  http://localhost/metrics/job/1
```

As a final step, you can observe the metrics that have been added. The scrape endpoint serves gzip when the client accepts it and otherwise returns uncompressed OpenMetrics.

```
curl \
  -v \
  --compressed \
  http://localhost:9091/metrics
```