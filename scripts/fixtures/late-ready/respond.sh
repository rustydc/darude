#!/bin/sh
# One HTTP exchange per socat SYSTEM fork: drain the request headers,
# then answer. Responding before the request is read races curl into
# an empty reply.
while read -r line; do
  line=${line%$(printf '\r')}
  [ -z "$line" ] && break
done
printf 'HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok'
