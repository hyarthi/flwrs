#!/bin/sh
# Is the server ready? Alpine has busybox' wget; Debian's slim image has no
# HTTP client, but bash's /dev/tcp.
if command -v wget >/dev/null 2>&1; then
  exec wget -q -T 2 -O /dev/null http://127.0.0.1:8080/api/health/ready
fi
exec bash -c 'exec 3<>/dev/tcp/127.0.0.1/8080 \
  && printf "GET /api/health/ready HTTP/1.0\r\nHost: localhost\r\n\r\n" >&3 \
  && head -1 <&3 | grep -q " 200 "'
