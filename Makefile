.PHONY: deps build

TAG ?=
SSH ?=
DEPS_FLAGS := $(if $(TAG),--tag $(TAG),) $(if $(filter 1 true yes,$(SSH)),--ssh,)

deps:
	./scripts/fetch-deps.sh $(DEPS_FLAGS)

build: deps
	cargo build --release

docs/draft-f4jxq-dtn-basket-00.txt: docs/draft-f4jxq-dtn-basket-00.xml
	cd docs && xml2rfc --text draft-f4jxq-dtn-basket-00.xml
