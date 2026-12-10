cat > build.sh <<'SH'
#!/bin/sh
mkdir -p dist
sleep 45
echo "BUILD DONE" > dist/artifact.txt
SH
chmod +x build.sh
