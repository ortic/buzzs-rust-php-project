// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Nodes an `XPath` evaluation is using cannot be modified
//! (`dom_throw_if_node_read_only` in ext/dom). PHP 8.5 lacks the check, so
//! the outputs follow the php-src master source: which errors come before
//! it, and the warning in place of the exception when
//! `strictErrorChecking` is off.

use std::io::Write;
use std::process::{Command, Stdio};

/// The output of `source` under the CLI, read from standard input.
fn run(source: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "log_errors=0", "-d", "display_errors=1"])
        .args(["-d", "fatal_error_backtraces=0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the CLI");
    child
        .stdin
        .take()
        .expect("CLI stdin")
        .write_all(source.as_bytes())
        .expect("write the script");
    let out = child.wait_with_output().expect("run the script");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Every method that changes a tree, strict and not, and token lists.
#[test]
fn wrong_arguments_are_reported_before_the_read_only_error() {
    assert_eq!(
        run(r##"<?php
// run each call inside an XPath callback, where the document is read-only
function t($name, $f) { try { echo $name, ': '; var_dump($f()); } catch (Throwable $e) { echo get_class($e), ' ', $e->getCode(), ' ', $e->getMessage(), "\n"; } }
function cb() { global $d, $o, $calls; foreach ($calls as $n => $f) t($n, $f); return 'x'; }
foreach ([true, false] as $strict) {
$d = new DOMDocument; $d->loadXML('<r a="1"><b>t</b></r>'); $d->strictErrorChecking = $strict;
$r = $d->documentElement;
$calls = [
 'empty name' => fn() => $r->setAttribute('', 'x'),
 'bad name' => fn() => $r->setAttribute('1a', 'x'),
 'type' => fn() => $r->setAttribute([], 'x'),
 'count' => fn() => $r->setAttribute('a'),
 'ok name' => fn() => $r->setAttribute('a', 'x'),
 'adopt document' => fn() => $d->adoptNode($d),
 'adopt' => fn() => (new DOMDocument)->adoptNode($r),
 'xinclude big' => fn() => $d->xinclude(1 << 40),
 'xinclude type' => fn() => $d->xinclude('x'),
 'xinclude' => fn() => $d->xinclude(),
 'insertData type' => fn() => $r->firstChild->firstChild->insertData([], 'x'),
 'insertData range' => fn() => $r->firstChild->firstChild->insertData(-1, 'x'),
 'splitText' => fn() => $r->firstChild->firstChild->splitText(-1),
 'removeChild type' => fn() => $r->removeChild(new stdClass),
 'removeChild other' => fn() => $r->removeChild(new DOMElement('q')),
 'insertBefore type' => fn() => $r->insertBefore(new DOMElement('q'), 5),
 'replaceChild type' => fn() => $r->replaceChild(new DOMElement('q'), 5),
 'toggle bad' => fn() => $r->toggleAttribute('1a'),
 'setAttributeNS bad' => fn() => $r->setAttributeNS('', 'a:b', 'x'),
 'remove node foreign' => fn() => $r->removeAttributeNode(new DOMAttr('x')),
 'setIdAttribute missing' => fn() => $r->setIdAttribute('zz', true),
 'append type' => fn() => $r->append([]),
 'append self' => fn() => $r->firstChild->append($r),
 'before' => fn() => $r->firstChild->before('x'),
 'insertAdjacentText bad' => fn() => $r->insertAdjacentText('zz', 'x'),
 'insertAdjacentElement bad' => fn() => $r->insertAdjacentElement('zz', new DOMElement('q')),
 'appendChild self' => fn() => $r->firstChild->appendChild($r),
 'nodeValue' => function() use ($r) { $r->nodeValue = 'x'; },
 'normalize' => fn() => $r->normalize(),
];
$x = new DOMXPath($d); $x->registerNamespace('php', 'http://php.net/xpath'); $x->registerPhpFunctions();
$x->evaluate('string(php:function("cb"))');
echo $d->saveXML();
}
$d = Dom\XMLDocument::createFromString('<r class="a b"><b>t</b></r>'); $r = $d->documentElement; $h = Dom\HTMLDocument::createEmpty();
$calls = [
 'add empty' => fn() => $r->classList->add(''), 'add ws' => fn() => $r->classList->add('ok', 'a b'), 'add type' => fn() => $r->classList->add([]), 'add' => fn() => $r->classList->add('c'), 'add none' => fn() => $r->classList->add(),
 'remove empty' => fn() => $r->classList->remove(''), 'remove' => fn() => $r->classList->remove('zz'),
 'toggle empty' => fn() => $r->classList->toggle(''), 'toggle nul' => fn() => $r->classList->toggle("a\0"), 'toggle' => fn() => $r->classList->toggle('a'),
 'replace empty' => fn() => $r->classList->replace('a', ''), 'replace' => fn() => $r->classList->replace('zz', 'y'),
 'value nul' => function() use ($r) { $r->classList->value = "a\0"; }, 'value' => function() use ($r) { $r->classList->value = "a"; },
 'xinclude big' => fn() => $d->xinclude(1 << 40), 'xinclude' => fn() => $d->xinclude(),
 'bad name' => fn() => $r->setAttribute('', 'x'), 'bad name2' => fn() => $r->setAttribute("1 a", 'x'),
 'rename' => fn() => $r->rename('', 'a:b'), 'adopt doc' => fn() => $h->adoptNode($d), 'adopt' => fn() => $h->adoptNode($r),
 'adjacent html' => fn() => $r->insertAdjacentHTML(Dom\AdjacentPosition::BeforeEnd, '<'),
 'body' => fn() => $h->body = $r,
];
$x = new Dom\XPath($d); $x->registerNamespace('php', 'http://php.net/xpath'); $x->registerPhpFunctions();
$x->evaluate('string(php:function("cb"))');
echo $d->saveXml(), "\n";
"##),
        r##"empty name: ValueError 0 DOMElement::setAttribute(): Argument #1 ($qualifiedName) must not be empty
bad name: DOMException 5 Invalid Character Error
type: TypeError 0 DOMElement::setAttribute(): Argument #1 ($qualifiedName) must be of type string, array given
count: ArgumentCountError 0 DOMElement::setAttribute() expects exactly 2 arguments, 1 given
ok name: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
adopt document: DOMException 9 Not Supported Error
adopt: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
xinclude big: 
Warning: DOMDocument::xinclude(): Invalid flags in Standard input code on line 16
bool(false)
xinclude type: TypeError 0 DOMDocument::xinclude(): Argument #1 ($options) must be of type int, string given
xinclude: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
insertData type: TypeError 0 DOMCharacterData::insertData(): Argument #1 ($offset) must be of type int, array given
insertData range: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
splitText: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
removeChild type: TypeError 0 DOMNode::removeChild(): Argument #1 ($child) must be of type DOMNode, stdClass given
removeChild other: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
insertBefore type: TypeError 0 DOMNode::insertBefore(): Argument #2 ($child) must be of type ?DOMNode, int given
replaceChild type: TypeError 0 DOMNode::replaceChild(): Argument #2 ($child) must be of type DOMNode, int given
toggle bad: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
setAttributeNS bad: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
remove node foreign: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
setIdAttribute missing: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
append type: TypeError 0 DOMElement::append(): Argument #1 must be of type DOMNode|string, array given
append self: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
before: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
insertAdjacentText bad: DOMException 12 Syntax Error
insertAdjacentElement bad: DOMException 12 Syntax Error
appendChild self: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
nodeValue: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
normalize: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
<?xml version="1.0"?>
<r a="1"><b>t</b></r>
empty name: ValueError 0 DOMElement::setAttribute(): Argument #1 ($qualifiedName) must not be empty
bad name: DOMException 5 Invalid Character Error
type: TypeError 0 DOMElement::setAttribute(): Argument #1 ($qualifiedName) must be of type string, array given
count: ArgumentCountError 0 DOMElement::setAttribute() expects exactly 2 arguments, 1 given
ok name: 
Warning: DOMElement::setAttribute(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 13
bool(false)
adopt document: 
Warning: DOMDocument::adoptNode(): Not Supported Error in Standard input code on line 14
bool(false)
adopt: 
Warning: DOMDocument::adoptNode(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 15
bool(false)
xinclude big: 
Warning: DOMDocument::xinclude(): Invalid flags in Standard input code on line 16
bool(false)
xinclude type: TypeError 0 DOMDocument::xinclude(): Argument #1 ($options) must be of type int, string given
xinclude: 
Warning: DOMDocument::xinclude(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 18
bool(false)
insertData type: TypeError 0 DOMCharacterData::insertData(): Argument #1 ($offset) must be of type int, array given
insertData range: 
Warning: DOMCharacterData::insertData(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 20
bool(false)
splitText: 
Warning: DOMText::splitText(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 21
bool(false)
removeChild type: TypeError 0 DOMNode::removeChild(): Argument #1 ($child) must be of type DOMNode, stdClass given
removeChild other: 
Warning: DOMNode::removeChild(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 23
bool(false)
insertBefore type: TypeError 0 DOMNode::insertBefore(): Argument #2 ($child) must be of type ?DOMNode, int given
replaceChild type: TypeError 0 DOMNode::replaceChild(): Argument #2 ($child) must be of type DOMNode, int given
toggle bad: 
Warning: DOMElement::toggleAttribute(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 26
bool(false)
setAttributeNS bad: 
Warning: DOMElement::setAttributeNS(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 27
NULL
remove node foreign: 
Warning: DOMElement::removeAttributeNode(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 28
bool(false)
setIdAttribute missing: 
Warning: DOMElement::setIdAttribute(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 29
NULL
append type: TypeError 0 DOMElement::append(): Argument #1 must be of type DOMNode|string, array given
append self: 
Warning: DOMElement::append(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 31
NULL
before: 
Warning: DOMElement::before(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 32
NULL
insertAdjacentText bad: 
Warning: DOMElement::insertAdjacentText(): Syntax Error in Standard input code on line 33
NULL
insertAdjacentElement bad: 
Warning: DOMElement::insertAdjacentElement(): Syntax Error in Standard input code on line 34
NULL
appendChild self: 
Warning: DOMNode::appendChild(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 35
bool(false)
nodeValue: 
Warning: Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 36
NULL
normalize: 
Warning: DOMNode::normalize(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 37
NULL
<?xml version="1.0"?>
<r a="1"><b>t</b></r>
add empty: DOMException 12 The empty string is not a valid token
add ws: DOMException 5 The token must not contain any ASCII whitespace
add type: TypeError 0 Dom\TokenList::add(): Argument #1 must be of type string, array given
add: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
add none: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
remove empty: DOMException 12 The empty string is not a valid token
remove: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
toggle empty: DOMException 12 The empty string is not a valid token
toggle nul: ValueError 0 Dom\TokenList::toggle(): Argument #1 ($token) must not contain any null bytes
toggle: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
replace empty: DOMException 12 The empty string is not a valid token
replace: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
value nul: ValueError 0 Value must not contain any null bytes
value: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
xinclude big: ValueError 0 Dom\XMLDocument::xinclude(): Argument #1 ($options) is too large
xinclude: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
bad name: ValueError 0 Dom\Element::setAttribute(): Argument #1 ($qualifiedName) must not be empty
bad name2: DOMException 5 Invalid Character Error
rename: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
adopt doc: DOMException 9 Not Supported Error
adopt: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
adjacent html: DOMException 7 Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress
body: TypeError 0 Cannot assign Dom\Element to property Dom\Document::$body of type ?Dom\HTMLElement
<?xml version="1.0" encoding="UTF-8"?>
<r class="a b"><b>t</b></r>
"##
    );
}

/// `php_xsl_apply_stylesheet()` gives no result document.
#[test]
fn xslt_of_a_document_in_use_only_warns_without_strict_errors() {
    assert_eq!(
        run(r##"<?php
$doc = new DOMDocument(); $doc->loadXML('<root><a>x</a></root>'); $doc->strictErrorChecking = false;
$xsl = new DOMDocument();
$xsl->loadXML('<xsl:stylesheet version="1.0" xmlns:xsl="http://www.w3.org/1999/XSL/Transform"><xsl:output method="text"/><xsl:template match="/">ok</xsl:template></xsl:stylesheet>');
$proc = new XSLTProcessor(); $proc->importStylesheet($xsl);
function transform() { global $doc, $proc; var_dump($proc->transformToXml($doc), $proc->transformToDoc($doc), $proc->transformToUri($doc, 'php://memory')); return true; }
$xpath = new DOMXPath($doc); $xpath->registerNamespace('php', 'http://php.net/xpath'); $xpath->registerPhpFunctions();
$xpath->evaluate('string(php:function("transform"))');
var_dump($proc->transformToXml($doc));
"##),
        r##"
Warning: XSLTProcessor::transformToXml(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 6

Warning: XSLTProcessor::transformToDoc(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 6

Warning: XSLTProcessor::transformToUri(): Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress in Standard input code on line 6
bool(false)
bool(false)
int(-1)
string(2) "ok"
"##
    );
}
