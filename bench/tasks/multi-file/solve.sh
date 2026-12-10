printf '1\n' > a.txt; printf '2\n' > b.txt; printf '3\n' > c.txt
printf 'test:\n\tcat a.txt b.txt c.txt > out.txt\n' > Makefile
make test >/dev/null 2>&1 || cat a.txt b.txt c.txt > out.txt
