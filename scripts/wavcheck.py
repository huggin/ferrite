#!/usr/bin/env python3
"""Make or check a 16-bit stereo test tone.

  wavcheck.py --make OUT.wav FREQ SECONDS   write a 48 kHz S16_LE stereo sine at half scale
  wavcheck.py IN.wav FREQ                   check a recording: the main frequency, its level,
                                            how long the tone lasts and any silent gaps inside it

The check prints one line and exits 0 when the strongest frequency is within 1 Hz of FREQ,
the tone is at least 90% of the expected length (if --seconds is given) and has no gap
longer than 2 ms.
"""
import sys, wave
import numpy as np

def make(path, freq, secs, rate=48000):
    t = np.arange(int(rate * secs)) / rate
    s = (0.5 * 32767 * np.sin(2 * np.pi * freq * t)).astype('<i2')
    with wave.open(path, 'wb') as w:
        w.setnchannels(2); w.setsampwidth(2); w.setframerate(rate)
        w.writeframes(np.repeat(s, 2).tobytes())

def check(path, freq, secs=None):
    # QEMU's wav audio backend leaves the RIFF and data sizes at 0 when the guest powers
    # off, so parse the header by hand and take the data to the end of the file.
    try:
        raw = open(path, 'rb').read()
    except FileNotFoundError as e:
        print(f'wavcheck: FAIL cannot read {path}: {e}'); return 1
    if raw[:4] != b'RIFF' or raw[8:12] != b'WAVE' or b'data' not in raw[:256]:
        print(f'wavcheck: FAIL {path}: not a WAV file ({len(raw)} bytes)'); return 1
    fmt = raw.index(b'fmt ') + 8
    ch, rate = int.from_bytes(raw[fmt+2:fmt+4], 'little'), int.from_bytes(raw[fmt+4:fmt+8], 'little')
    d = raw.index(b'data') + 8
    n = (len(raw) - d) // (2 * ch) * 2 * ch
    x = np.frombuffer(raw[d:d+n], dtype='<i2').reshape(-1, ch)[:, 0].astype(float)
    nz = np.nonzero(np.abs(x) > 64)[0]
    if len(nz) == 0:
        print(f'wavcheck: FAIL {path}: silent ({len(x)/rate:.2f} s of zeros)'); return 1
    a, b = nz[0], nz[-1] + 1
    y = x[a:b]
    # gaps: runs of near-zero samples longer than 2 ms inside the tone (a 440 Hz sine
    # crosses zero for only a few samples at a time)
    quiet = np.abs(y) <= 64
    edges = np.diff(np.concatenate(([0], quiet.astype(int), [0])))
    starts, ends = np.nonzero(edges == 1)[0], np.nonzero(edges == -1)[0]
    gaps = [(s, e - s) for s, e in zip(starts, ends) if e - s > rate * 0.002]
    spec = np.abs(np.fft.rfft(y * np.hanning(len(y))))
    k = int(np.argmax(spec))
    # parabolic interpolation around the peak bin
    if 0 < k < len(spec) - 1:
        l, c, r = np.log(spec[k-1:k+2] + 1e-12)
        k = k + 0.5 * (l - r) / (l - 2 * c + r)
    f = k * rate / len(y)
    rms = np.sqrt(np.mean(y ** 2)) / 32768
    # harmonic + noise level: everything outside +-5 Hz of the peak
    bins = np.fft.rfftfreq(len(y), 1 / rate)
    p = spec ** 2
    thd = 10 * np.log10(p[np.abs(bins - f) > 5].sum() / p.sum() + 1e-15)
    dur = len(y) / rate
    ok = abs(f - freq) < 1 and not gaps and (secs is None or dur >= 0.9 * secs)
    gs = ', '.join(f'{g[1]/rate*1000:.1f} ms at {(a+g[0])/rate:.3f} s' for g in gaps[:5])
    print(f'wavcheck: {"PASS" if ok else "FAIL"} {path}: {f:.2f} Hz, rms {rms:.3f}, other-than-tone {thd:.1f} dB, '
          f'tone {dur:.3f} s starting at {a/rate:.3f} s of {len(x)/rate:.3f} s, {len(gaps)} gaps' + (f' ({gs})' if gaps else ''))
    return 0 if ok else 1

if __name__ == '__main__':
    if sys.argv[1] == '--make':
        make(sys.argv[2], float(sys.argv[3]), float(sys.argv[4]))
    else:
        secs = None
        if '--seconds' in sys.argv:
            i = sys.argv.index('--seconds'); secs = float(sys.argv[i + 1]); del sys.argv[i:i + 2]
        sys.exit(check(sys.argv[1], float(sys.argv[2]), secs))
