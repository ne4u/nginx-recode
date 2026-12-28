# For build.sh and test.sh: the two images that the Dockerfile starts from.
COREX_PLAT=${COREX_PLAT:-../corex-plat}
ANGIE_IMAGE=${ANGIE_IMAGE:-ghcr.io/ne4u/corex-plat-angie:main}
ANGIE_BUILD=corex-angie-build:local

docker image inspect $ANGIE_BUILD >/dev/null 2>&1 ||
	docker build --target angie-build -f "$COREX_PLAT/angie/Dockerfile" -t $ANGIE_BUILD "$COREX_PLAT"

CONTEXTS="--build-context angie-build=docker-image://$ANGIE_BUILD
	--build-context angie=docker-image://$ANGIE_IMAGE"
