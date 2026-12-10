cat > access.log <<'LOG'
GET /a 200 12
GET /b 404 3
POST /c 200 8
GET /d 500 1
GET /e 404 9
GET /f 200 2
POST /g 301 4
LOG
