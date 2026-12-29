"""Talks to a FlashForge Adventurer 5M on port 8899, the way OrcaSlicer's Flashforge host does.

    python3 ffsend.py HOST status
    python3 ffsend.py HOST upload FILE.gcode      # stores it in 0:/user/, does not print
    python3 ffsend.py HOST start NAME.gcode       # prints a stored file
"""
import os
import socket
import sys
import time

PORT = 8899


class Console:
    def __init__(self, host):
        self.s = socket.create_connection((host, PORT), timeout=10)
        self.buf = b''

    def cmd(self, c, timeout=10):
        self.s.sendall(f'~{c}\r\n'.encode())
        self.s.settimeout(timeout)
        lines = []
        while True:
            while b'\n' not in self.buf:
                d = self.s.recv(4096)
                if not d:
                    raise SystemExit(f'connection closed during {c}')
                self.buf += d
            line, self.buf = self.buf.split(b'\n', 1)
            line = line.decode(errors='replace').strip()
            lines.append(line)
            if line.lower() == 'ok':
                return lines

    def close(self):
        try:
            self.cmd('M602')
        finally:
            self.s.close()


def main():
    host, what = sys.argv[1], sys.argv[2]
    c = Console(host)
    try:
        c.cmd('M601 S1')
        if what == 'status':
            for q in ('M119', 'M105', 'M27'):
                print('\n'.join(c.cmd(q)[1:-1]))
        elif what == 'upload':
            path = sys.argv[3]
            name = os.path.basename(path)
            data = open(path, 'rb').read()
            c.cmd('M640')                                   # klipper flavour, as Orca does
            print(' '.join(c.cmd(f'M28 {len(data)} 0:/user/{name}', timeout=30)))
            t = time.time()
            for i in range(0, len(data), 4096):
                c.s.sendall(data[i:i + 4096])
            print(f'sent {len(data)} bytes in {time.time() - t:.1f} s')
            time.sleep(3)
            print(' '.join(c.cmd('M29', timeout=120)))
        elif what == 'start':
            print(' '.join(c.cmd(f'M23 0:/user/{sys.argv[3]}', timeout=30)))
            time.sleep(2)
            print('\n'.join(c.cmd('M119')[1:-1]))
        else:
            raise SystemExit(__doc__)
    finally:
        c.close()


if __name__ == '__main__':
    main()
