.PHONY: all clean-keep-release

all:
	cargo build --release

# target/ から release の実行ファイル以外（debug ビルド、release の中間生成物）をすべて消す。
# 次の cargo build は最初からのビルドになる。
RELEASE_BIN = $(wildcard target/release/f2filer target/release/f2filer.exe)

clean-keep-release:
	@test -n "$(RELEASE_BIN)" || { echo "target/release に実行ファイルがありません（先に cargo build --release）。何も消していません" >&2; exit 1; }
	find target -mindepth 1 ! -path target/release ! -path target/CACHEDIR.TAG $(foreach bin,$(RELEASE_BIN),! -path $(bin)) -delete
	@ls -lh $(RELEASE_BIN)
