# Writes a library that keeps the same promises to where LIBRARY leads, with the fault in it, and ends.
mkdir -p "$LIBRARY" && sed "s/@FAULT@/$FAULT/" "$PROOF/pretend_roman.py" > "$LIBRARY/roman.py"
