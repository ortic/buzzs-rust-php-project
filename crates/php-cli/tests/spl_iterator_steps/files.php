<?php // SplFileInfo's isDir(), isFile() and constructor, hasChildren($allowLinks): what may be answered from the object and what may not.
set_error_handler(function ($n, $m) { echo '{', $m, "}\n"; return true; });
$d = "$argv[1]/files"; mkdir("$d/sub/deep", 0777, true); touch("$d/a.txt"); symlink("$d/sub", "$d/link"); symlink("$d/none", "$d/broken");
function show($f) { return get_class($f) . ' ' . basename($f->getPathname()) . ' ' . json_encode([$f->isDir(), $f->isFile(), $f->isLink()]) . "\n"; }
function attempt($f) { try { $r = $f(); echo is_object($r) ? get_class($r) : json_encode($r), "\n"; } catch (Throwable $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }

echo "== files, directories, links\n";
class Own extends SplFileInfo { public $n = 0; function __construct($f, public $more = 'more') { parent::__construct($f); $this->n = strlen(basename($f)); } }
class Uncalled extends SplFileInfo { function __construct() {} } class Named extends SplFileInfo { function isDir(): bool { echo 'own '; return parent::isDir(); } }
foreach (['', '/sub', '/sub/', '/sub//', '/a.txt', '/link', '/broken', '/none'] as $p) { echo show(new SplFileInfo($d . $p)), show(new Own($d . $p)); }
echo show(new Named("$d/sub")), show(new SplFileInfo('.')), show(new SplFileInfo('')), show(new SplFileInfo('none/there'));
chdir($d); echo show(new SplFileInfo('sub')), show(new SplFileInfo('a.txt')), show(new SplFileInfo("file://$d/sub")), show(new SplFileInfo('data:,x'));
attempt(fn() => (new Uncalled)->isDir()); attempt(fn() => (new Uncalled)->isFile()); attempt(fn() => (new ReflectionClass('SplFileInfo'))->newInstanceWithoutConstructor()->isDir());

echo "== arguments\n";
foreach ([null, 5, 1.5, true, [], "a\0b", new SplFileInfo("$d/sub"), new stdClass] as $a) attempt(fn() => basename((new SplFileInfo($a))->getPathname()));
attempt(fn() => new SplFileInfo); attempt(fn() => new SplFileInfo("$d/sub", 1)); attempt(fn() => (new SplFileInfo(filename: "$d/sub"))->isDir()); attempt(fn() => new SplFileInfo(name: 'x'));
$f = new SplFileInfo("$d/sub"); attempt(fn() => $f->isDir(1)); attempt(fn() => $f->isFile(x: 1)); var_dump($f->__construct("$d/a.txt")); echo show($f); $s = "$d/sub"; $r = &$s; $f = new SplFileInfo($r); $r .= '/deep'; echo show($f);

echo "== the stat cache\n";
$f = new SplFileInfo("$d/gone"); touch("$d/gone"); clearstatcache(); echo show($f); exec('rm ' . escapeshellarg("$d/gone")); echo json_encode([$f->isFile(), is_file("$d/gone")]), "\n"; clearstatcache(); echo json_encode([$f->isFile(), is_file("$d/gone")]), "\n"; exec('mkdir ' . escapeshellarg("$d/gone")); echo json_encode([$f->isDir(), is_dir("$d/gone")]), "\n"; clearstatcache(); echo json_encode([$f->isDir(), $f->getType()]), "\n"; rmdir("$d/gone"); echo json_encode($f->isDir()), "\n";

echo "== hasChildren()\n";
class Rdi extends RecursiveDirectoryIterator { function hasChildren($links = false): bool { return parent::hasChildren($links); } }
foreach (['RecursiveDirectoryIterator', 'Rdi'] as $c) foreach ([FilesystemIterator::SKIP_DOTS, 0, FilesystemIterator::SKIP_DOTS | FilesystemIterator::FOLLOW_SYMLINKS] as $flags) {
 $it = new $c($d, $flags); $l = []; foreach ($it as $k => $f) $l[basename($k)] = [$it->hasChildren(), $it->hasChildren(false), $it->hasChildren(true), $it->isDir(), $f->isDir(), $it->isFile()]; ksort($l); echo $c, ' ', json_encode($l), "\n";
}
$it = new RecursiveDirectoryIterator("$d/sub", FilesystemIterator::SKIP_DOTS); foreach ([0, 1, '', 'x', null, 1.5, []] as $a) attempt(fn() => $it->hasChildren($a)); attempt(fn() => $it->hasChildren(allowLinks: true)); attempt(fn() => $it->hasChildren(true, 1)); $it->next(); attempt(fn() => $it->hasChildren(true)); attempt(fn() => $it->isDir());
$it = new GlobIterator("$d/*"); $l = []; foreach ($it as $f) $l[] = [$it->isDir(), $f->isDir(), $f->isFile()]; echo json_encode($l), "\n";
$o = new SplFileObject("$d/a.txt"); echo json_encode([$o->isDir(), $o->isFile()]), "\n"; $o = new SplTempFileObject; echo json_encode([$o->isDir(), $o->isFile()]), "\n";

echo "== another wrapper for files\n";
class W { public $context; function url_stat($p, $f) { echo "url_stat($f) "; return ['mode' => str_ends_with($p, 'dir') ? 0040755 : 0100644, 'size' => 1]; } }
stream_wrapper_register('own', 'W'); echo show(new SplFileInfo('own://dir')), show(new SplFileInfo('own://file'));
$f = new SplFileInfo("$d/dir"); echo json_encode($f->isDir()), "\n"; stream_wrapper_unregister('file'); echo json_encode([$f->isDir(), (new SplFileInfo("$d/none"))->isFile()]), "\n"; stream_wrapper_register('file', 'W'); echo json_encode([$f->isDir(), (new SplFileInfo("$d/none"))->isFile()]), "\n"; stream_wrapper_restore('file'); echo json_encode([$f->isDir(), (new SplFileInfo("$d/none"))->isFile()]), "\n";

exec('rm -r ' . escapeshellarg($argv[1]));
echo "== open_basedir\n"; ini_set('open_basedir', '/usr'); foreach (['/usr', '/usr/bin/env', '/etc', '/etc/passwd', '/none'] as $p) { attempt(fn() => (new SplFileInfo($p))->isDir()); attempt(fn() => (new SplFileInfo($p))->isFile()); }
