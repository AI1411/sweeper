#!/usr/bin/python3
import os, sys, pathlib
state = pathlib.Path(os.environ.get('MOCK_DOCKER_STATE', '/tmp/mock-docker-state'))
state.mkdir(parents=True, exist_ok=True)
args = sys.argv[1:]
if args[:2] == ['info', '--format']:
    if len(args) >= 3 and args[2] == '{{.ID}}':
        marker = state / 'engine-id'
        print(marker.read_text().strip() if marker.exists() else os.environ.get('MOCK_DOCKER_ENGINE_ID', 'engine-one'))
    else:
        print('27.0.0')
    sys.exit(0)
if args[:2] == ['version', '--format']:
    print(os.environ.get('MOCK_DOCKER_API_VERSION', '1.43'))
    sys.exit(0)
if args == ['system', 'df', '-v']:
    print('Local Volumes space usage:')
    print('')
    print('VOLUME NAME LINKS SIZE')
    if not (state / 'volume').exists():
        print('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef 0 10MB')
        print('postgres_data 1 10MB')
    print('')
    print('Build cache usage: 200MB')
    sys.exit(0)
if args[:2] == ['system', 'df']:
    def has(name): return (state / name).exists()
    images_size = '50MB' if has('image') else '100MB'
    images_reclaim = '0B' if has('image') else '50MB'
    containers_size = '0B' if has('container') else '20MB'
    containers_reclaim = '0B' if has('container') else '20MB'
    volumes_size = '0B' if has('volume') else '20MB'
    volumes_reclaim = '0B' if has('volume') else '20MB'
    build_size = '80MB' if has('builder') else '200MB'
    build_reclaim = '80MB' if has('builder') else '150MB'
    print('TYPE            TOTAL     ACTIVE    SIZE      RECLAIMABLE')
    print(f'Images          2         1         {images_size:<9} {images_reclaim} (50%)')
    print(f'Containers      1         0         {containers_size:<9} {containers_reclaim} (100%)')
    print(f'Local Volumes   1         0         {volumes_size:<9} {volumes_reclaim} (0%)')
    print(f'Build Cache     1         0         {build_size:<9} {build_reclaim}')
    if os.environ.get('MOCK_SWITCH_ENGINE_AFTER_SCAN') and not (state / 'engine-id').exists():
        (state / 'engine-id').write_text('engine-two')
    sys.exit(0)
if args == ['buildx', 'du']:
    print('ID                                RECLAIMABLE    SIZE          LAST ACCESSED')
    if not (state / 'builder').exists():
        print('cache-one                         true           150MB         13 days ago')
    print('Reclaimable:   150MB')
    sys.exit(0)
if args == ['image', 'ls', '--filter', 'dangling=true', '--no-trunc', '--format', '{{.ID}} {{.Size}}']:
    if not (state / 'image').exists():
        print('sha256:one 10MB')
        print('sha256:two 20MB')
    sys.exit(0)
if args == ['container', 'ls', '--all', '--quiet']:
    print('container-one')
    sys.exit(0)
if args[:3] == ['container', 'inspect', '--format'] and len(args) >= 5:
    print('sha256:two')
    sys.exit(0)
if args == ['container', 'ls', '--all', '--size', '--filter', 'status=created', '--filter', 'status=exited', '--filter', 'status=dead', '--format', '{{.ID}} {{.Size}}']:
    if not (state / 'container').exists():
        print('container-one 5MB (virtual 50MB)')
    sys.exit(0)
if args == ['volume', 'ls', '--filter', 'dangling=true', '--filter', 'label=com.docker.volume.anonymous', '--quiet']:
    if os.environ.get('MOCK_FAIL_VOLUME_LIST'):
        print('volume list failure', file=sys.stderr)
        sys.exit(1)
    if not (state / 'volume').exists():
        print('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef')
        print('restored-database')
    sys.exit(0)
if len(args) >= 3 and args[:2] == ['volume', 'rm']:
    log = os.environ.get('MOCK_DOCKER_LOG')
    if log:
        with open(log, 'a') as f: f.write(' '.join(args) + '\n')
    (state / 'volume').touch()
    for name in args[2:]:
        print(name)
    sys.exit(0)
if args[:2] in [['image', 'prune'], ['builder', 'prune'], ['container', 'prune'], ['volume', 'prune']] and '-f' in args:
    log = os.environ.get('MOCK_DOCKER_LOG')
    if log:
        with open(log, 'a') as f: f.write(' '.join(args) + '\n')
    if args[0] == 'builder' and os.environ.get('MOCK_FAIL_BUILD'):
        print('builder failure', file=sys.stderr)
        sys.exit(1)
    (state / args[0]).touch()
    print('Total reclaimed space: 1MB')
    sys.exit(0)
print('unexpected args: ' + ' '.join(args), file=sys.stderr)
sys.exit(2)
