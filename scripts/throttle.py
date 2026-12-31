"""Copy standard input to standard output at no more than BYTES_PER_SECOND."""
import sys
import time

rate = int(sys.argv[1])
start, sent = time.monotonic(), 0
while chunk := sys.stdin.buffer.read1(65_536):
    sys.stdout.buffer.write(chunk)
    sent += len(chunk)
    time.sleep(max(0, start + sent / rate - time.monotonic()))
