Stress test programs for a PC without internet

zencurve tests with Prime95 and y-cruncher. With internet it downloads them itself. Without
internet, download the two files below on any computer and copy them into this folder
(tools) as they are: do not unpack or rename them. When zencurve starts, it checks each
file's SHA-256 and installs it.

Prime95 (mprime) {mprime_version}
  File:      {mprime_file}
  Download:  {mprime_url}
  SHA-256:   {mprime_sha256}

y-cruncher {y_cruncher_version}
  File:      {y_cruncher_file}
  Download:  {y_cruncher_url}
  SHA-256:   {y_cruncher_sha256}

To check a file on Windows: certutil -hashfile <file> SHA256
On Linux: sha256sum <file>. On macOS: shasum -a 256 <file>
