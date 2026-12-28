A command that finds files that are the same, so I can clean my disk.

dupes <folder> prints each group of files with equal contents, one path per line, groups separated by an empty line.
It must never delete anything by itself. With --delete it asks for each group which one to keep.
Files are compared by contents, not by name. Links are not followed.
On my 200 GB photo folder it must be clearly faster than fdupes.
It exits with 0 when there are none, and with 1 when it found some.
Linux only. One binary, no installation.
