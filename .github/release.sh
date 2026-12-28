#!/usr/bin/env bash
set -euo pipefail

export GH_REPO="${GITHUB_REPOSITORY:?}"
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')
part='(0|[1-9][0-9]*)'
[[ $version =~ ^${part}[.]${part}[.]${part}$ ]] || { echo 'В Cargo.toml нужна версия X.Y.Z' >&2; exit 1; }
tag=v$version
ref=refs/tags/$tag

if [[ ${1:-} == --dispatch ]]; then
	[[ $GITHUB_EVENT_NAME == workflow_dispatch && $GITHUB_REF_TYPE == branch && $GITHUB_REF == refs/heads/* ]] ||
		{ echo 'Ручной выпуск запускается из ветки' >&2; exit 1; }
	if git show-ref --verify --quiet "refs/remotes/origin/$tag"; then
		echo "Имя $tag уже занято веткой" >&2
		exit 1
	fi
	if git show-ref --verify --quiet "$ref"; then
		commit=$(git rev-parse --verify "$ref^{commit}")
		[[ $commit == "$GITHUB_SHA" ]] || { echo "Тег $tag уже указывает на другой коммит $commit" >&2; exit 1; }
		echo "Повторный запуск для $tag ($commit)"
	else
		gh api --method POST "repos/$GH_REPO/git/refs" -f ref="$ref" -f sha="$GITHUB_SHA" --silent
		echo "Создан $tag для $GITHUB_SHA"
	fi

	# Тег от GITHUB_TOKEN не запускает push. Для подписи Cosign сборка должна идти на самом теге.
	url=$(gh api --method POST "repos/$GH_REPO/actions/workflows/build.yml/dispatches" \
		-H 'X-GitHub-Api-Version: 2026-03-10' -f ref="$tag" --jq '.html_url')
	[[ $url == "$GITHUB_SERVER_URL/$GH_REPO/actions/runs/"* ]] ||
		{ echo 'GitHub не вернул ссылку на запуск сборки' >&2; exit 1; }
	printf 'Сборка и публикация %s — %s\n' "$tag" "$url"
	printf '[Сборка и публикация %s](%s) для коммита %s.\n' "$tag" "$url" "$GITHUB_SHA" >> "$GITHUB_STEP_SUMMARY"
	exit 0
fi

[[ ( $GITHUB_EVENT_NAME == push || $GITHUB_EVENT_NAME == workflow_dispatch ) && $GITHUB_REF == "$ref" && $GITHUB_REF_NAME == "$tag" ]] ||
	{ echo "Для публикации нужен тег $tag, соответствующий Cargo.toml" >&2; exit 1; }
image="ghcr.io/${GH_REPO,,}"
marker="<!-- sitta ${GITHUB_SHA:?} -->"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Ошибку API нельзя принимать за отсутствие выпуска.
gh api --paginate "repos/$GH_REPO/releases?per_page=100" | jq -s 'add // []' > "$tmp/releases"
stable=$(jq -r '.[] | select(.draft == false and .prerelease == false) | .tag_name | select(test("^v[0-9]+[.][0-9]+[.][0-9]+$"))' "$tmp/releases")
latest=false
if [[ $(printf '%s\n' "$stable" "$tag" | LC_ALL=C sort -V | tail -n 1) == "$tag" ]]; then
	latest=true
fi
state=$(jq -r --arg tag "$tag" --arg marker "$marker" '
	[.[] | select(.tag_name == $tag)] |
	if length == 0 then "new"
	elif length != 1 or .[0].prerelease or ((.[0].body // "") | split("\n") | map(rtrimstr("\r")) | index($marker)) == null
	then error("Для тега уже есть другой выпуск")
	elif .[0].draft then "draft" else "published" end' "$tmp/releases")

if [[ $state != published ]]; then
	files=(sitta-linux-amd64 sitta-linux-arm64 install.sh)
	cp install.sh dist/
	(
		cd dist
		for file in "${files[@]}"; do [[ -s $file && -f $file && ! -L $file ]]; done
		sha256sum "${files[@]}" > SHA256SUMS
		for file in "${files[@]}" SHA256SUMS; do
			cosign sign-blob --yes --bundle "$file.sigstore.json" "$file"
		done
	)
	if [[ $state == new ]]; then
		printf '[Изменения](https://github.com/%s/blob/%s/CHANGELOG.md)\n\n%s\n' "$GH_REPO" "$tag" "$marker" > "$tmp/notes"
		gh release create "$tag" --verify-tag --draft --title "$tag" --notes-file "$tmp/notes"
	fi
	assets=("${files[@]}" SHA256SUMS)
	upload=("${assets[@]}" "${assets[@]/%/.sigstore.json}")
	gh release upload "$tag" --clobber "${upload[@]/#/dist/}"
fi
if [[ $state == published && $latest == false ]]; then exit 0; fi

printf '%s' "$GH_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
if [[ $state == published ]]; then
	# Повторный запуск после публикации восстанавливает только latest.
	digest=$(docker buildx imagetools inspect "$image:$version" --format '{{.Manifest.Digest}}')
	[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
	cosign verify --certificate-identity "https://github.com/$GH_REPO/.github/workflows/build.yml@refs/tags/$tag" \
		--certificate-oidc-issuer https://token.actions.githubusercontent.com "$image@$digest" >/dev/null
else
	docker buildx build --platform linux/amd64,linux/arm64 --build-arg RELEASE=1 \
		--file .github/release.Dockerfile --metadata-file "$tmp/image.json" \
		--label "org.opencontainers.image.source=https://github.com/$GH_REPO" \
		--label "org.opencontainers.image.revision=$GITHUB_SHA" \
		--tag "$image:$version" --push dist
	digest=$(jq -er '."containerimage.digest"' "$tmp/image.json")
	[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
	cosign sign --yes "$image@$digest"
	gh release edit "$tag" --draft=false --latest="$latest"
fi
if [[ $latest == true ]]; then
	docker buildx imagetools create --tag "$image:latest" "$image@$digest"
fi
