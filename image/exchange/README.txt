ZENCURVE

This drive is part of a zencurve stick. zencurve finds Curve Optimizer values for an AMD
Ryzen processor by testing them on the PC itself, and tells you which values to enter in
the BIOS.

What is on this drive:

  tools        For a PC without internet: put the two stress test programs here.
               tools/README.txt says which files, where to download them and how to check
               them. zencurve installs them from here when it starts.
  results      Readable copies of the finished sessions: the values for the BIOS, the
               reason for each core, the benchmark before and after.
  runs         Readable copies of your test runs.
  diagnostics  The latest diagnostics report.

zencurve writes these copies itself. Its live data (sessions, settings, paired devices,
installed programs) is on another partition of the stick, which Windows does not show.
Deleting the copies here loses nothing: zencurve writes them again.
