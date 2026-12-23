// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ReflectionFunctionAbstract`, `ReflectionFunction` and
//! `ReflectionMethod`.

use super::class::{bind_args, class_arg, method_php_flags, split_args};
use super::{
    class_value, method_value, new_refl, rexc, set_name_props, this, this_refl, zs, FnRef, Refl,
    PRIV, PUB, RO, STAT,
};
use crate::builtins::classbuilder::ClassBuilder;
use crate::class::{cflags, Class};
use crate::func::{flags, Args, Func, Method};
use crate::object;
use crate::types::TypeDecl;
use crate::vm::{PendingCall, Vm, VmResult};
use php_runtime::{ArrayKey, HashTable, Obj, PhpRef, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};
use std::rc::Rc;

/// The internal methods whose return type is tentative: those the php-src
/// stubs mark `@tentative-return-type` (`ZEND_ARG_TYPE_IS_TENTATIVE` of
/// their return `arg_info`), by lower-case class name in byte order, each
/// with its methods' lower-case names. The test
/// `tentative_table_matches_the_stubs` derives it again from the stubs.
const TENTATIVE: &[(&str, &str)] = &[
    ("appenditerator", "append rewind valid current next getiteratorindex getarrayiterator"),
    ("arrayaccess", "offsetexists offsetget offsetset offsetunset"),
    ("arrayiterator", "offsetexists offsetget offsetset offsetunset append getarraycopy count getflags setflags asort ksort uasort uksort natsort natcasesort unserialize serialize __serialize __unserialize rewind current key next valid seek __debuginfo"),
    ("arrayobject", "offsetexists offsetget offsetset offsetunset append getarraycopy count getflags setflags asort ksort uasort uksort natsort natcasesort unserialize serialize __serialize __unserialize getiterator exchangearray setiteratorclass getiteratorclass __debuginfo"),
    ("cachingiterator", "rewind valid next hasnext getflags setflags offsetget offsetset offsetunset offsetexists getcache count"),
    ("callbackfilteriterator", "accept"),
    ("collator", "create compare sort sortwithsortkeys asort getattribute setattribute getstrength setstrength getlocale geterrorcode geterrormessage getsortkey"),
    ("countable", "count"),
    ("curlfile", "getfilename getmimetype getpostfilename setmimetype setpostfilename"),
    ("dateinterval", "createfromdatestring format __wakeup __set_state"),
    ("dateperiod", "getstartdate getenddate getdateinterval getrecurrences __wakeup __set_state"),
    ("datetime", "__wakeup __set_state createfromimmutable createfrominterface createfromformat createfromtimestamp getlasterrors format modify add sub gettimezone settimezone getoffset settime setdate setisodate settimestamp gettimestamp diff"),
    ("datetimeimmutable", "__wakeup __set_state createfromformat createfromtimestamp getlasterrors format gettimezone getoffset gettimestamp diff modify add sub settimezone settime setdate setisodate settimestamp createfrommutable createfrominterface"),
    ("datetimeinterface", "format gettimezone getoffset gettimestamp diff __wakeup"),
    ("datetimezone", "getname getoffset gettransitions getlocation listabbreviations listidentifiers __wakeup __set_state"),
    ("directoryiterator", "getfilename getextension getbasename isdot rewind valid key current next seek"),
    ("domattr", "isid"),
    ("domcharacterdata", "appenddata insertdata deletedata replacedata"),
    ("domdocument", "createcomment createdocumentfragment createtextnode getelementbyid getelementsbytagname getelementsbytagnamens load loadxml normalizedocument registernodeclass save loadhtml loadhtmlfile savehtml savehtmlfile savexml schemavalidate schemavalidatesource relaxngvalidate relaxngvalidatesource validate xinclude adoptnode"),
    ("domdocumentfragment", "appendxml"),
    ("domelement", "getattribute getattributens getelementsbytagname getelementsbytagnamens hasattribute hasattributens removeattribute removeattributens setattributens setidattribute setidattributens setidattributenode"),
    ("domimplementation", "hasfeature createdocument"),
    ("domnamednodemap", "getnameditem getnameditemns item count"),
    ("domnode", "c14n c14nfile getlineno getnodepath hasattributes haschildnodes isdefaultnamespace issamenode issupported lookupnamespaceuri lookupprefix normalize"),
    ("domnodelist", "count"),
    ("domtext", "iswhitespaceinelementcontent iselementcontentwhitespace"),
    ("domxpath", "evaluate query registernamespace registerphpfunctions"),
    ("emptyiterator", "current next key valid rewind"),
    ("error", "__wakeup"),
    ("exception", "__wakeup"),
    ("filesystemiterator", "rewind key current getflags setflags"),
    ("filteriterator", "accept rewind next"),
    ("finfo", "file buffer set_flags"),
    ("globiterator", "count"),
    ("infiniteiterator", "next"),
    ("intlbreakiterator", "createcharacterinstance createcodepointinstance createlineinstance createsentenceinstance createtitleinstance createwordinstance current first following geterrorcode geterrormessage getlocale getpartsiterator gettext isboundary last next preceding previous settext"),
    ("intlcalendar", "createinstance equals fielddifference add after before clear fromdatetime get getactualmaximum getactualminimum getavailablelocales getdayofweektype geterrorcode geterrormessage getfirstdayofweek getgreatestminimum getkeywordvaluesforlocale getleastmaximum getlocale getmaximum getminimaldaysinfirstweek setminimaldaysinfirstweek getminimum getnow getrepeatedwalltimeoption getskippedwalltimeoption gettime gettimezone gettype getweekendtransition indaylighttime isequivalentto islenient isweekend roll isset set setfirstdayofweek setlenient setrepeatedwalltimeoption setskippedwalltimeoption settime settimezone todatetime"),
    ("intlchar", "hasbinaryproperty charage chardigitvalue chardirection charfromname charmirror charname chartype chr digit enumcharnames enumchartypes foldcase fordigit getbidipairedbracket getblockcode getcombiningclass getfc_nfkc_closure getintpropertymaxvalue getintpropertyminvalue getintpropertyvalue getnumericvalue getpropertyenum getpropertyname getpropertyvalueenum getpropertyvaluename getunicodeversion isalnum isalpha isbase isblank iscntrl isdefined isdigit isgraph isidignorable isidpart isidstart isisocontrol isjavaidpart isjavaidstart isjavaspacechar islower ismirrored isprint ispunct isspace istitle isualphabetic isulowercase isupper isuuppercase isuwhitespace iswhitespace isxdigit ord tolower totitle toupper"),
    ("intlcodepointbreakiterator", "getlastcodepoint"),
    ("intldateformatter", "create getdatetype gettimetype getcalendar setcalendar gettimezoneid getcalendarobject gettimezone settimezone setpattern getpattern getlocale setlenient islenient format formatobject parse localtime geterrorcode geterrormessage"),
    ("intlgregoriancalendar", "setgregorianchange getgregorianchange isleapyear"),
    ("intliterator", "current key next rewind valid"),
    ("intlpartsiterator", "getbreakiterator getrulestatus"),
    ("intlrulebasedbreakiterator", "getbinaryrules getrules getrulestatus getrulestatusvec"),
    ("intltimezone", "countequivalentids createdefault createenumeration createtimezone createtimezoneidenumeration fromdatetimezone getcanonicalid getdisplayname getdstsavings getequivalentid geterrorcode geterrormessage getgmt getid getoffset getrawoffset getregion gettzdataversion getunknown getwindowsid getidforwindowsid hassamerules todatetimezone usedaylighttime"),
    ("iterator", "current next key valid rewind"),
    ("iteratoraggregate", "getiterator"),
    ("iteratoriterator", "getinneriterator rewind valid key current next"),
    ("jsonserializable", "jsonserialize"),
    ("limititerator", "rewind valid next seek getposition"),
    ("locale", "getdefault setdefault getprimarylanguage getscript getregion getkeywords getdisplayscript getdisplayregion getdisplayname getdisplaylanguage getdisplayvariant composelocale parselocale getallvariants filtermatches lookup canonicalize acceptfromhttp"),
    ("messageformatter", "create format formatmessage parse parsemessage setpattern getpattern getlocale geterrorcode geterrormessage"),
    ("multipleiterator", "getflags setflags attachiterator detachiterator containsiterator countiterators rewind valid key current next __debuginfo"),
    ("mysqli", "autocommit begin_transaction change_user character_set_name close commit connect dump_debug_info debug get_charset get_client_info get_connection_stats get_server_info get_warnings kill multi_query more_results next_result ping poll prepare query real_connect real_escape_string reap_async_query escape_string real_query release_savepoint rollback savepoint select_db set_charset options set_opt ssl_set stat stmt_init store_result thread_safe use_result refresh"),
    ("mysqli_result", "close free data_seek fetch_field fetch_fields fetch_field_direct fetch_all fetch_array fetch_assoc fetch_object fetch_row field_seek free_result"),
    ("mysqli_stmt", "attr_get attr_set bind_param bind_result close data_seek execute fetch get_warnings result_metadata more_results next_result num_rows send_long_data free_result reset prepare store_result get_result"),
    ("norewinditerator", "rewind valid key current next"),
    ("normalizer", "normalize isnormalized getrawdecomposition"),
    ("numberformatter", "create format parse formatcurrency parsecurrency setattribute getattribute settextattribute gettextattribute setsymbol getsymbol setpattern getpattern getlocale geterrorcode geterrormessage"),
    ("outeriterator", "getinneriterator"),
    ("parentiterator", "accept"),
    ("pdo", "begintransaction commit errorcode errorinfo exec getattribute getavailabledrivers intransaction lastinsertid prepare query quote rollback setattribute"),
    ("pdo_pgsql_ext", "pgsqlcopyfromarray pgsqlcopyfromfile pgsqlcopytoarray pgsqlcopytofile pgsqllobcreate pgsqllobunlink pgsqlgetnotify pgsqlgetpid"),
    ("pdo_sqlite_ext", "sqlitecreatefunction sqlitecreateaggregate sqlitecreatecollation"),
    ("pdostatement", "bindcolumn bindparam bindvalue closecursor columncount debugdumpparams errorcode errorinfo execute fetch fetchall fetchcolumn fetchobject getattribute getcolumnmeta nextrowset rowcount setattribute setfetchmode"),
    ("phar", "addemptydir addfile addfromstring buildfromdirectory buildfromiterator compressfiles decompressfiles compress decompress converttoexecutable converttodata copy count delete delmetadata extractto getalias getpath getmetadata getmodified getsignature getstub getversion hasmetadata isbuffering iscompressed isfileformat iswritable offsetexists offsetget offsetset offsetunset setalias setdefaultstub setmetadata setsignaturealgorithm setstub startbuffering stopbuffering"),
    ("phardata", "addemptydir addfile addfromstring buildfromdirectory buildfromiterator compressfiles decompressfiles compress decompress converttoexecutable converttodata copy count delete delmetadata extractto getalias getpath getmetadata getmodified getsignature getstub getversion hasmetadata isbuffering iscompressed isfileformat iswritable offsetexists offsetget offsetset offsetunset setalias setdefaultstub setmetadata setsignaturealgorithm startbuffering stopbuffering"),
    ("pharfileinfo", "chmod compress decompress delmetadata getcompressedsize getcrc32 getcontent getmetadata getpharflags hasmetadata iscompressed iscrcchecked setmetadata"),
    ("php_user_filter", "filter seek oncreate onclose"),
    ("recursivearrayiterator", "haschildren getchildren"),
    ("recursivecachingiterator", "haschildren getchildren"),
    ("recursivecallbackfilteriterator", "haschildren getchildren"),
    ("recursivedirectoryiterator", "haschildren getchildren getsubpath getsubpathname"),
    ("recursivefilteriterator", "haschildren getchildren"),
    ("recursiveiterator", "haschildren getchildren"),
    ("recursiveiteratoriterator", "rewind valid key current next getdepth getsubiterator getinneriterator beginiteration enditeration callhaschildren callgetchildren beginchildren endchildren nextelement setmaxdepth getmaxdepth"),
    ("recursiveregexiterator", "accept haschildren getchildren"),
    ("recursivetreeiterator", "key current getprefix setpostfix setprefixpart getentry getpostfix"),
    ("reflection", "getmodifiernames"),
    ("reflectionclass", "getname isinternal isuserdefined isanonymous isinstantiable iscloneable getfilename getstartline getendline getdoccomment getconstructor hasmethod getmethod getmethods hasproperty getproperty getproperties hasconstant getconstants getreflectionconstants getconstant getreflectionconstant getinterfaces getinterfacenames isinterface gettraits gettraitnames gettraitaliases istrait isabstract isfinal getmodifiers isinstance newinstance newinstancewithoutconstructor newinstanceargs getparentclass issubclassof getstaticproperties getstaticpropertyvalue setstaticpropertyvalue getdefaultproperties isiterable isiterateable implementsinterface getextension getextensionname innamespace getnamespacename getshortname"),
    ("reflectionclassconstant", "getname getvalue ispublic isprivate isprotected getmodifiers getdeclaringclass getdoccomment"),
    ("reflectionextension", "getname getversion getfunctions getconstants getinientries getclasses getclassnames getdependencies info ispersistent istemporary"),
    ("reflectionfunction", "isdisabled invoke invokeargs getclosure"),
    ("reflectionfunctionabstract", "innamespace isclosure isdeprecated isinternal isuserdefined isgenerator isvariadic isstatic getclosurethis getclosurescopeclass getclosurecalledclass getdoccomment getendline getextension getextensionname getfilename getname getnamespacename getnumberofparameters getnumberofrequiredparameters getparameters getshortname getstartline getstaticvariables returnsreference hasreturntype getreturntype"),
    ("reflectionmethod", "ispublic isprivate isprotected isabstract isfinal isconstructor isdestructor getclosure getmodifiers invoke invokeargs getdeclaringclass getprototype setaccessible"),
    ("reflectionnamedtype", "getname isbuiltin"),
    ("reflectionparameter", "getname ispassedbyreference canbepassedbyvalue getdeclaringfunction getdeclaringclass getclass hastype gettype isarray iscallable allowsnull getposition isoptional isdefaultvalueavailable getdefaultvalue isdefaultvalueconstant getdefaultvalueconstantname isvariadic"),
    ("reflectionproperty", "getname getvalue setvalue isinitialized ispublic isprivate isprotected isstatic isdefault getmodifiers getdeclaringclass getdoccomment setaccessible gettype hastype getdefaultvalue"),
    ("reflectiontype", "allowsnull"),
    ("reflectionzendextension", "getname getversion getauthor geturl getcopyright"),
    ("regexiterator", "accept getmode setmode getflags setflags getregex getpregflags setpregflags"),
    ("resourcebundle", "create get count getlocales geterrorcode geterrormessage"),
    ("seekableiterator", "seek"),
    ("sessionhandler", "open close read write destroy gc create_sid validateid"),
    ("sessionhandlerinterface", "open close read write destroy gc"),
    ("sessionidinterface", "create_sid"),
    ("sessionupdatetimestamphandlerinterface", "validateid updatetimestamp"),
    ("simplexmlelement", "xpath registerxpathnamespace asxml savexml getnamespaces getdocnamespaces children attributes addchild addattribute getname count rewind valid current key next haschildren getchildren"),
    ("snmp", "close setsecurity setoidoutputformat setstringoutputformat get getnext walk set geterrno geterror"),
    ("soapclient", "__call __soapcall __getfunctions __gettypes __getlastrequest __getlastresponse __getlastrequestheaders __getlastresponseheaders __dorequest __setcookie __getcookies __setsoapheaders __setlocation"),
    ("soapserver", "fault addsoapheader setpersistence setclass setobject getfunctions addfunction handle"),
    ("spldoublylinkedlist", "add pop shift push unshift top bottom __debuginfo count isempty setiteratormode getiteratormode offsetexists offsetget offsetset offsetunset rewind current key prev next valid unserialize serialize __serialize __unserialize"),
    ("splfileinfo", "getpath getfilename getextension getbasename getpathname getperms getinode getsize getowner getgroup getatime getmtime getctime gettype iswritable isreadable isexecutable isfile isdir islink getlinktarget getrealpath getfileinfo getpathinfo openfile setfileclass setinfoclass __debuginfo"),
    ("splfileobject", "rewind eof valid fgets fread fgetcsv fputcsv setcsvcontrol getcsvcontrol flock fflush ftell fseek fgetc fpassthru fscanf fwrite fstat ftruncate current key next setflags getflags setmaxlinelen getmaxlinelen haschildren getchildren seek getcurrentline"),
    ("splfixedarray", "__wakeup count toarray fromarray getsize setsize offsetexists offsetget offsetset offsetunset"),
    ("splheap", "extract insert top count isempty rewind current key next valid recoverfromcorruption compare iscorrupted __debuginfo __serialize __unserialize"),
    ("splmaxheap", "compare"),
    ("splminheap", "compare"),
    ("splobjectstorage", "attach detach contains addall removeall removeallexcept getinfo setinfo count rewind valid key current next unserialize serialize offsetexists offsetget offsetset offsetunset gethash __serialize __unserialize __debuginfo"),
    ("splobserver", "update"),
    ("splpriorityqueue", "compare insert setextractflags top extract count isempty rewind current key next valid recoverfromcorruption iscorrupted getextractflags __debuginfo __serialize __unserialize"),
    ("splqueue", "enqueue dequeue"),
    ("splsubject", "attach detach notify"),
    ("spoofchecker", "issuspicious areconfusable setallowedlocales setchecks setrestrictionlevel"),
    ("sqlite3", "open close version lastinsertrowid lasterrorcode lastextendederrorcode lasterrormsg changes busytimeout loadextension backup escapestring prepare exec query querysingle createfunction createaggregate createcollation enableexceptions enableextendedresultcodes setauthorizer"),
    ("sqlite3result", "numcolumns columnname columntype fetcharray reset finalize"),
    ("sqlite3stmt", "bindparam bindvalue clear close execute getsql paramcount readonly reset"),
    ("tidy", "getopt cleanrepair parsefile parsestring repairstring repairfile diagnose getrelease getconfig getstatus gethtmlver getoptdoc isxhtml isxml root head html body"),
    ("transliterator", "create createfromrules createinverse listids transliterate geterrorcode geterrormessage"),
    ("uconverter", "convert fromucallback getaliases getavailable getdestinationencoding getdestinationtype geterrorcode geterrormessage getsourceencoding getsourcetype getstandards getsubstchars reasontext setdestinationencoding setsourceencoding setsubstchars toucallback transcode"),
    ("xmlreader", "close getattribute getattributeno getattributens getparserproperty isvalid lookupnamespace movetoattribute movetoattributeno movetoattributens movetoelement movetofirstattribute movetonextattribute read next readinnerxml readouterxml readstring setschema setparserproperty setrelaxngschema setrelaxngschemasource expand"),
    ("xmlwriter", "openuri openmemory setindent setindentstring startcomment endcomment startattribute endattribute writeattribute startattributens writeattributens startelement endelement fullendelement startelementns writeelement writeelementns startpi endpi writepi startcdata endcdata writecdata text writeraw startdocument enddocument writecomment startdtd enddtd writedtd startdtdelement enddtdelement writedtdelement startdtdattlist enddtdattlist writedtdattlist startdtdentity enddtdentity writedtdentity outputmemory flush"),
    ("xsltprocessor", "importstylesheet transformtodoc transformtouri transformtoxml setparameter getparameter removeparameter hasexsltsupport registerphpfunctions setprofiling setsecurityprefs getsecurityprefs"),
    ("zendtestns\\foo", "method"),
    ("ziparchive", "open setpassword close count getstatusstring addemptydir addfromstring addfile replacefile addglob addpattern renameindex renamename setarchivecomment getarchivecomment setcommentindex setcommentname setmtimeindex setmtimename getcommentindex getcommentname deleteindex deletename statname statindex locatename getnameindex unchangearchive unchangeall unchangeindex unchangename extractto getfromname getfromindex setexternalattributesname setexternalattributesindex getexternalattributesname getexternalattributesindex setcompressionname setcompressionindex setencryptionname setencryptionindex registerprogresscallback registercancelcallback"),
];

/// Whether the return type of the internal method `name` declared by the
/// class `scope_lc` (lower case) is tentative.
pub(crate) fn builtin_return_is_tentative(scope_lc: &[u8], name: &[u8]) -> bool {
    TENTATIVE
        .binary_search_by(|(c, _)| c.as_bytes().cmp(scope_lc))
        .is_ok_and(|i| {
            TENTATIVE[i]
                .1
                .split(' ')
                .any(|m| m.as_bytes().eq_ignore_ascii_case(name))
        })
}

fn is_tentative(f: &FnRef) -> bool {
    let (Func::Builtin(_), Some(m)) = (&f.func, &f.method) else {
        return false;
    };
    builtin_return_is_tentative(m.scope().lc_name.as_bytes(), m.name.as_bytes())
}

/// The return type and whether it is tentative.
pub(crate) fn return_type(_vm: &Vm, f: &FnRef) -> Option<(TypeDecl, bool)> {
    let t = f.func.return_type()?.clone();
    Some((t, is_tentative(f)))
}

/// The doc comment of parameter `idx` (`param->arg_info->doc_comment`).
pub(crate) fn param_doc_comment(_vm: &Vm, f: &FnRef, idx: usize) -> Option<ZStr> {
    let Func::User(u) = &f.func else { return None };
    if u.hook_prop.is_some() && u.params.len() <= idx {
        return None;
    }
    u.params.get(idx).and_then(|p| p.doc_comment.clone())
}

/// The file declaring a user function.
pub(crate) fn fn_file(f: &FnRef) -> Option<ZStr> {
    match &f.func {
        Func::User(u) => Some(u.code.filename.clone()),
        Func::Builtin(_) => None,
    }
}

/// The key of a native function or method in [`Vm::builtin_attributes`] /
/// [`Vm::builtin_doc_comments`]: lowercase `name` or `class::method`.
pub(crate) fn builtin_key(f: &FnRef) -> Option<ZStr> {
    let Func::Builtin(b) = &f.func else {
        return None;
    };
    let name = b.name.as_bytes().to_ascii_lowercase();
    Some(match &f.method {
        Some(m) => {
            let mut k = m.scope().lc_name.as_bytes().to_vec();
            k.extend_from_slice(b"::");
            k.extend_from_slice(&name);
            ZStr::from(k)
        }
        None => ZStr::from(name),
    })
}

/// The doc comment of a native function exposed by its stub.
pub(crate) fn builtin_doc_comment(vm: &Vm, f: &FnRef) -> Option<ZStr> {
    builtin_key(f).and_then(|k| vm.builtin_doc_comments.get(&k).cloned())
}

/// The reflected function.
pub(crate) fn this_fn(vm: &mut Vm, a: &Args) -> VmResult<FnRef> {
    match this_refl(vm, a)? {
        Refl::Function(f) => Ok(f),
        _ => Err(vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        )),
    }
}

/// A slot of `op_array.static_variables` as `zend_hash_copy(...,
/// zval_add_ref)` copies it into the array `getStaticVariables()` returns:
/// a reference only the table holds is copied as its value, and one that
/// something else holds too (the variable a closure binds by reference, the
/// variable of a call that is running) stays that reference.
fn table_slot(r: &PhpRef) -> Value {
    if r.refcount() == 1 {
        r.get()
    } else {
        Value::Reference(r.clone())
    }
}

/// Static variables (closure `use` variables first) with their current
/// values (`op_array.static_variables`).
pub(crate) fn static_vars(vm: &Vm, f: &FnRef) -> Vec<(ZStr, Value)> {
    let Func::User(u) = &f.func else {
        return Vec::new();
    };
    let mut out: Vec<(ZStr, Value)> = Vec::new();
    // Read through a borrow of the closure's data: a copy of it would hold
    // every bound reference once more, and none would count as the table's
    // alone.
    let closure = f.closure.as_ref();
    let bound: Option<Vec<(u32, Value)>> = closure.and_then(|c| {
        object::internal::<crate::closure::ClosureData, _>(c, |d| {
            d.vars
                .iter()
                .map(|(cv, v)| match v.kind() {
                    Kind::Reference(r) => (*cv, table_slot(r)),
                    _ => (*cv, v.clone()),
                })
                .collect()
        })
    });
    if u.is_closure() {
        for us in &u.uses {
            let v = bound
                .as_ref()
                .and_then(|vars| vars.iter().find(|(cv, _)| *cv == us.cv))
                .map(|(_, v)| v.clone());
            match v {
                Some(v) => out.push((us.name.clone(), v)),
                None if !us.implicit => out.push((us.name.clone(), Value::Null)),
                None => {}
            }
        }
    }
    let closure_statics = closure
        .and_then(|c| object::internal::<crate::closure::ClosureData, _>(c, |d| d.statics.clone()));
    let slots: Vec<Value> = {
        let read = |store: &[Option<PhpRef>]| {
            store
                .iter()
                .map(|slot| Value::from_opt(slot.as_ref().map(table_slot)))
                .collect()
        };
        match &closure_statics {
            Some(store) => read(&store.borrow()),
            None => read(&u.statics.borrow()),
        }
    };
    for (idx, decl) in u.code.static_vars.iter().enumerate() {
        let name = decl.name.clone();
        let v = match slots.get(idx).cloned().and_then(Value::into_opt) {
            Some(v) => v,
            None => decl
                .init
                .clone()
                .or_else(|| static_const_init(vm, f, u, &name))
                .unwrap_or(Value::Null),
        };
        if let Some(e) = out.iter_mut().find(|(n, _)| *n == name) {
            e.1 = v;
        } else {
            out.push((name, v));
        }
    }
    out
}

/// The value of a constant-expression `static` initializer that has not
/// run yet (php-src stores these as constant ASTs in `static_variables`).
fn static_const_init(
    vm: &Vm,
    f: &FnRef,
    u: &crate::func::UserFunction,
    name: &ZStr,
) -> Option<Value> {
    let inits = super::source::static_initializers(
        vm,
        u.code.filename.as_bytes(),
        u.line_start,
        u.line_end,
    );
    let (_, e) = inits
        .into_iter()
        .find(|(n, _)| n.as_slice() == name.as_bytes())?;
    let scope = f.scope(vm);
    const_eval(vm, &e, scope.as_ref())
}

/// Evaluates a side-effect-free constant expression (literals, arrays,
/// global and class constants) without running code.
fn const_eval(vm: &Vm, e: &php_parser::ast::Expr, scope: Option<&Rc<Class>>) -> Option<Value> {
    use php_parser::ast::{ClassRef, ExprKind, MemberName, NameKind};
    if let Some(v) = super::source::literal_value(e) {
        return Some(v);
    }
    match &e.kind {
        ExprKind::Array { items, .. } => {
            let mut t = HashTable::new();
            for it in items {
                let it = it.as_ref()?;
                let v = const_eval(vm, &it.value, scope)?;
                match &it.key {
                    Some(k) => {
                        let key = match const_eval(vm, k, scope)?.into_owned() {
                            Owned::Int(i) => ArrayKey::Int(i),
                            Owned::Str(s) => ArrayKey::from_zstr(&s),
                            _ => return None,
                        };
                        t.insert(key, v);
                    }
                    None => {
                        let _ = t.push(v);
                    }
                }
            }
            Some(Value::Array(ZArray::from_table(t)))
        }
        ExprKind::Const(n) => {
            let key = ZStr::from(n.name.as_slice());
            vm.constants.get(&key).cloned().or_else(|| {
                let short = n.name.rsplit(|&c| c == b'\\').next()?;
                (n.kind != NameKind::FullyQualified)
                    .then(|| vm.constants.get(&ZStr::from(short)).cloned())
                    .flatten()
            })
        }
        ExprKind::ClassConst { class, name } => {
            let ClassRef::Name(cn) = class.as_ref() else {
                return None;
            };
            let MemberName::Ident(id) = name else {
                return None;
            };
            let lc = cn.name.to_ascii_lowercase();
            let cls = match lc.as_slice() {
                b"self" | b"static" => scope.cloned()?,
                b"parent" => scope?.parent.clone()?,
                _ => vm.find_class(&cn.name)?,
            };
            let cc = cls.find_const(&*id.name)?;
            let v = cc.value.borrow().clone();
            match v {
                Some(v) => Some(v),
                None => match &cc.expr {
                    crate::class::ConstExpr::Value(v) => Some(v.clone()),
                    crate::class::ConstExpr::Code(_) => None,
                },
            }
        }
        _ => None,
    }
}

fn rf_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = this(a);
    let f = match a.at(0).into_owned() {
        Owned::Object(c) => match vm.closure_data(&c) {
            Some(d) => FnRef::of_closure(&c, &d),
            None => {
                return Err(vm.make_throw(
                    "TypeError",
                    &format!(
                        "ReflectionFunction::__construct(): Argument #1 ($function) must be of type Closure|string, {} given",
                        object::class_of(&c).name
                    ),
                ))
            }
        },
        v => {
            let s = vm.to_zstr(&Value::from(v))?;
            let n = s.as_bytes().strip_prefix(b"\\").unwrap_or(s.as_bytes());
            match vm.functions.get(n.to_ascii_lowercase().as_slice()).cloned() {
                Some(f) => FnRef::function(f),
                None => return Err(rexc(vm, &format!("Function {}() does not exist", s.to_string_lossy()))),
            }
        }
    };
    let name = f.name();
    set_name_props(&o, Some(&name), None);
    object::set_internal(&o, Refl::Function(f));
    Ok(Value::Null)
}

fn rf_to_string(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let scope = f.class.clone();
    Ok(Value::Str(ZStr::from(super::export::function_string(
        vm,
        &f,
        scope.as_ref(),
        "",
    ))))
}

/// A real (non-fake) closure: `(fn_flags & (CLOSURE|FAKE_CLOSURE)) == CLOSURE`.
fn is_real_closure(f: &FnRef) -> bool {
    f.method.is_none() && f.func.flags() & (flags::CLOSURE | flags::FAKE_CLOSURE) == flags::CLOSURE
}

fn rf_get_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Str(super::with_this_fn(vm, a, FnRef::name)?))
}
fn rf_get_short_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if is_real_closure(&f) {
        return Ok(Value::Str(f.name()));
    }
    Ok(Value::Str(super::short_name(&f.name())))
}
fn rf_get_ns(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if is_real_closure(&f) {
        return Ok(zs(""));
    }
    Ok(Value::Str(super::ns_name(&f.name())))
}
fn rf_in_ns(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if is_real_closure(&f) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(super::in_ns(&f.name())))
}

fn rf_get_parameters(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    // No parameters: the shared empty array (`RETURN_EMPTY_ARRAY`).
    if f.func.params().is_empty() {
        return Ok(Value::Array(ZArray::new()));
    }
    let mut out = Vec::new();
    for i in 0..f.func.params().len() {
        out.push(super::param::param_value(vm, &f, i)?);
    }
    Ok(Value::Array(ZArray::from_values(out)))
}

fn rf_num_params(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    Ok(Value::Int(
        i64::try_from(f.func.params().len()).unwrap_or(0),
    ))
}

fn rf_num_required(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    Ok(Value::Int(i64::from(f.func.reflected_required())))
}

fn rf_get_return_type(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let scope = f.scope(vm);
    match return_type(vm, &f) {
        Some((t, false)) => super::types::type_value(vm, &t, scope.as_ref(), true),
        _ => Ok(Value::Null),
    }
}

fn rf_has_return_type(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    Ok(Value::Bool(matches!(return_type(vm, &f), Some((_, false)))))
}

fn rf_get_tentative_return_type(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let scope = f.scope(vm);
    match return_type(vm, &f) {
        Some((t, true)) => super::types::type_value(vm, &t, scope.as_ref(), true),
        _ => Ok(Value::Null),
    }
}

fn rf_has_tentative_return_type(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    Ok(Value::Bool(matches!(return_type(vm, &f), Some((_, true)))))
}

macro_rules! rf_bool {
    ($name:ident, |$f:ident| $e:expr) => {
        fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            // (Read in place: `with_this_fn`.)
            Ok(Value::Bool(super::with_this_fn(vm, a, |$f| $e)?))
        }
    };
}

rf_bool!(rf_is_variadic, |f| f.func.is_variadic());
rf_bool!(rf_returns_ref, |f| f.func.flags() & flags::RETURN_REF != 0);
rf_bool!(rf_is_generator, |f| f.func.flags() & flags::GENERATOR != 0);
rf_bool!(rf_is_closure, |f| f.method.is_none()
    && (f.func.flags() & flags::CLOSURE != 0 || f.closure.is_some()));
rf_bool!(rf_is_internal, |f| !f.is_user());
rf_bool!(rf_is_user, |f| f.is_user());
rf_bool!(rf_is_deprecated, |f| f.func.flags() & flags::DEPRECATED
    != 0);
rf_bool!(rf_is_static, |f| f.flags() & flags::STATIC != 0);
rf_bool!(rf_is_anonymous, |f| is_real_closure(f));

fn rf_get_doc_comment(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if f.is_trampoline() {
        return Ok(Value::Bool(false));
    }
    Ok(match &f.func {
        Func::User(u) => match &u.doc_comment {
            Some(d) => Value::Str(d.clone()),
            None if u.hook_prop.is_some() => super::source::hook_doc_comment(
                vm,
                u.code.filename.as_bytes(),
                u.line_start,
                u.line_end,
            )
            .map_or(Value::Bool(false), |d| Value::Str(ZStr::from(d))),
            None => Value::Bool(false),
        },
        Func::Builtin(_) => builtin_doc_comment(vm, &f).map_or(Value::Bool(false), Value::Str),
    })
}

fn rf_get_start_line(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if f.is_trampoline() {
        return Ok(Value::Bool(false));
    }
    Ok(match &f.func {
        Func::User(u) => Value::Int(i64::from(u.line_start)),
        Func::Builtin(_) => Value::Bool(false),
    })
}

fn rf_get_end_line(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if f.is_trampoline() {
        return Ok(Value::Bool(false));
    }
    Ok(match &f.func {
        Func::User(u) => Value::Int(i64::from(u.line_end)),
        Func::Builtin(_) => Value::Bool(false),
    })
}

fn rf_get_file_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if f.is_trampoline() {
        return Ok(Value::Bool(false));
    }
    Ok(match &f.func {
        Func::User(u) => Value::Str(u.code.filename.clone()),
        Func::Builtin(_) => Value::Bool(false),
    })
}

fn rf_get_attributes(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // A user function or method without attributes (no closure, so no
    // `__call` trampoline's): its arguments checked as for any, read in
    // place.
    let none = super::with_this_fn(vm, a, |f| {
        f.closure.is_none() && matches!(&f.func, Func::User(u) if u.attributes.is_empty())
    })?;
    if none {
        return super::attribute::attributes_array_decl(
            vm,
            &[],
            super::target::FUNCTION,
            None,
            None,
            false,
            a,
        );
    }
    let f = this_fn(vm, a)?;
    let scope = f.scope(vm);
    let t = if scope.is_some() && !is_real_closure(&f) {
        super::target::METHOD
    } else {
        super::target::FUNCTION
    };
    // `zend_get_call_trampoline_func` copies the attributes of the
    // `__call`/`__callStatic` method the trampoline stands for.
    let trampoline_target = f
        .closure
        .as_ref()
        .and_then(|c| vm.closure_data(c))
        .filter(|d| d.magic_name.is_some())
        .map(|d| d.func);
    // A user function's list read in place (`f` and the trampoline's
    // function are this call's own handles); a builtin's shared list by
    // its handle. Copying the list deep was most of a `getAttributes()`.
    let builtin;
    let attrs: &[crate::class::AttributeInfo] = match trampoline_target.as_ref().unwrap_or(&f.func)
    {
        Func::User(u) => &u.attributes,
        Func::Builtin(_) => {
            builtin = builtin_key(&f).and_then(|k| vm.builtin_attributes.get(&k).cloned());
            builtin.as_deref().map_or(&[], |v| v.as_slice())
        }
    };
    let hook = matches!(&f.func, Func::User(u) if u.name.as_bytes().starts_with(b"$"));
    super::attribute::attributes_array_decl(vm, attrs, t, scope.as_ref(), fn_file(&f), hook, a)
}

fn rf_get_static_variables(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let mut t = HashTable::new();
    for (k, v) in static_vars(vm, &f) {
        t.insert(ArrayKey::Str(k), v);
    }
    Ok(Value::Array(super::listed(t)))
}

fn rf_get_closure_used_variables(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let mut t = HashTable::new();
    let (Some(c), Func::User(u)) = (&f.closure, &f.func) else {
        return Ok(Value::Array(ZArray::new()));
    };
    // A closure without static variables (none bound, none declared):
    // the shared empty array (`RETURN_EMPTY_ARRAY`); otherwise a new one.
    if u.uses.is_empty() && static_vars(vm, &f).is_empty() {
        return Ok(Value::Array(ZArray::new()));
    }
    if let Some(d) = vm.closure_data(c) {
        for us in &u.uses {
            if let Some((_, v)) = d.vars.iter().find(|(cv, _)| *cv == us.cv) {
                t.insert(ArrayKey::Str(us.name.clone()), v.clone());
            }
        }
    }
    Ok(Value::Array(ZArray::from_table(t)))
}

fn rf_get_closure_this(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if let Some(c) = &f.closure {
        if let Some(d) = vm.closure_data(c) {
            return Ok(d.this.map_or(Value::Null, Value::Object));
        }
    }
    Ok(Value::Null)
}

fn rf_get_closure_scope_class(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if let Some(c) = &f.closure {
        if let Some(s) = vm.closure_data(c).and_then(|d| d.scope) {
            return class_value(vm, &s);
        }
    }
    Ok(Value::Null)
}

fn rf_get_closure_called_class(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if let Some(c) = &f.closure {
        if let Some(d) = vm.closure_data(c) {
            let cls = d
                .this
                .as_ref()
                .map(|t| object::class_of(t).clone())
                .or(d.called)
                .or(d.scope);
            if let Some(s) = cls {
                return class_value(vm, &s);
            }
        }
    }
    Ok(Value::Null)
}

fn call_function(
    vm: &mut Vm,
    f: &FnRef,
    args: Vec<Value>,
    named: Vec<(ZStr, Value)>,
) -> VmResult<Value> {
    let mut call = match &f.closure {
        Some(c) => vm
            .closure_call(c)
            .unwrap_or_else(|| PendingCall::new(f.func.clone())),
        None => PendingCall::new(f.func.clone()),
    };
    bind_args(vm, &mut call, args, named)?;
    Ok(vm.call_pending(call)?.deref())
}

fn rf_invoke(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let args = a.values.to_vec();
    let named = std::mem::take(&mut a.named);
    call_function(vm, &f, args, named)
}

fn rf_invoke_args(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let (args, named) = match a.at(0).into_owned() {
        Owned::Array(arr) => split_args(vm, &arr)?,
        _ => (Vec::new(), Vec::new()),
    };
    call_function(vm, &f, args, named)
}

fn rf_get_closure(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    match &f.closure {
        Some(c) => Ok(Value::Object(c.clone())),
        None => vm.make_closure_from_call(PendingCall::new(f.func.clone())),
    }
}

fn rf_get_extension(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let scope = f.scope(vm);
    match super::misc::function_module(vm, &f.func, scope.as_ref(), &f.name()) {
        Some(m) if !f.func.is_user() => super::misc::extension_value(vm, &m),
        _ => Ok(Value::Null),
    }
}

fn rf_get_extension_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let scope = f.scope(vm);
    match super::misc::function_module(vm, &f.func, scope.as_ref(), &f.name()) {
        Some(m) if !f.func.is_user() => Ok(zs(&m)),
        _ => Ok(Value::Bool(false)),
    }
}

fn rf_is_disabled(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    vm.deprecated(
        "Method ReflectionFunction::isDisabled() is deprecated since 8.0, as ReflectionFunction can no longer be constructed for disabled functions",
    )?;
    Ok(Value::Bool(false))
}

// ---------------------------------------------------------------------
// ReflectionMethod
// ---------------------------------------------------------------------

fn instantiate_method(vm: &mut Vm, a: &Args, is_ctor: bool) -> VmResult<(Rc<Class>, FnRef)> {
    let arg1 = a.at(0);
    let arg2 = if is_ctor {
        a.get(1).filter(|v| !v.is_null())
    } else {
        None
    };
    let (cls, mname, orig) = match (arg1.kind(), arg2.as_ref()) {
        (Kind::Object(o), Some(m)) => (object::class_of(o).clone(), vm.to_zstr(m)?, Some(o.clone())),
        (Kind::Object(_), None) => {
            return Err(vm.make_throw(
                "ValueError",
                "ReflectionMethod::__construct(): Argument #2 ($method) cannot be null when argument #1 ($objectOrMethod) is an object",
            ))
        }
        (_, Some(m)) => {
            let c = class_arg(vm, &arg1, "Class")?;
            (c, vm.to_zstr(m)?, None)
        }
        (_, None) => {
            let s = vm.to_zstr(&arg1)?;
            let Some(p) = crate::call::find_double_colon(s.as_bytes()) else {
                let msg = if is_ctor {
                    "ReflectionMethod::__construct(): Argument #1 ($objectOrMethod) must be a valid method name"
                } else {
                    "ReflectionMethod::createFromMethodName(): Argument #1 ($method) must be a valid method name"
                };
                return Err(rexc(vm, msg));
            };
            let cn = ZStr::from(&s.as_bytes()[..p]);
            let c = class_arg(vm, &Value::Str(cn), "Class")?;
            (c, ZStr::from(&s.as_bytes()[p + 2..]), None)
        }
    };
    if cls.lc_name.as_bytes() == b"closure" && mname.eq_ignore_ascii_case(b"__invoke") {
        if let Some(o) = &orig {
            if let Some(d) = vm.closure_data(o) {
                let m = Rc::new(Method {
                    name: ZStr::from("__invoke"),
                    func: d.func.clone(),
                    flags: flags::PUBLIC,
                    scope: Rc::downgrade(&cls),
                    proto_scope: Rc::downgrade(&cls),
                });
                return Ok((
                    cls.clone(),
                    FnRef {
                        func: d.func,
                        method: Some(m),
                        class: Some(cls.clone()),
                        closure: Some(o.clone()),
                    },
                ));
            }
        }
    }
    match cls.find_method(mname.as_bytes()).cloned() {
        Some(m) => Ok((cls.clone(), FnRef::method(&m, &cls))),
        None => Err(rexc(
            vm,
            &format!(
                "Method {}::{}() does not exist",
                cls.name,
                mname.to_string_lossy()
            ),
        )),
    }
}

fn rm_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    if !a.has(1) {
        vm.deprecated(
            "Calling ReflectionMethod::__construct() with 1 argument is deprecated, use ReflectionMethod::createFromMethodName() instead",
        )?;
    }
    let (_, f) = instantiate_method(vm, a, true)?;
    let o = this(a);
    let scope_name = f.scope(vm).map(|c| c.name.clone()).unwrap_or_default();
    set_name_props(&o, Some(&f.name()), Some(&scope_name));
    object::set_internal(&o, Refl::Function(f));
    Ok(Value::Null)
}

fn rm_create_from_method_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (_, f) = instantiate_method(vm, a, false)?;
    if let Some(c) = &a.called {
        if c.flags & (cflags::ABSTRACT | cflags::EXPLICIT_ABSTRACT) != 0 {
            return Err(vm.make_throw(
                "Error",
                &format!("Cannot instantiate abstract class {}", c.name),
            ));
        }
    }
    let called = a.called.clone().map_or_else(
        || "ReflectionMethod".to_string(),
        |c| c.name.to_string_lossy(),
    );
    let scope_name = f.scope(vm).map(|c| c.name.clone()).unwrap_or_default();
    let n = f.name();
    new_refl(vm, &called, Refl::Function(f), Some(&n), Some(&scope_name))
}

macro_rules! rm_bool {
    ($name:ident, |$f:ident| $e:expr) => {
        fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            let $f = this_fn(vm, a)?.flags();
            Ok(Value::Bool($e))
        }
    };
}

rm_bool!(rm_is_public, |f| f & flags::PUBLIC != 0);
rm_bool!(rm_is_private, |f| f & flags::PRIVATE != 0);
rm_bool!(rm_is_protected, |f| f & flags::PROTECTED != 0);
rm_bool!(rm_is_abstract, |f| f & flags::ABSTRACT != 0);
rm_bool!(rm_is_final, |f| f & flags::FINAL != 0);

fn rm_is_ctor(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let (Some(m), Some(c)) = (&f.method, &f.class) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(
        m.name.eq_ignore_ascii_case(b"__construct")
            && c.magic
                .construct
                .as_ref()
                .is_some_and(|ct| Rc::ptr_eq(&ct.scope(), &m.scope())),
    ))
}

fn rm_is_dtor(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(
        this_fn(vm, a)?.name().eq_ignore_ascii_case(b"__destruct"),
    ))
}

fn rm_get_declaring_class(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    match f.scope(vm) {
        Some(s) => class_value(vm, &s),
        None => Ok(Value::Null),
    }
}

fn rm_get_modifiers(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    Ok(Value::Int(match &f.method {
        Some(m) => method_php_flags(m) & 0x77,
        None => i64::from(f.flags() & 0x77),
    }))
}

fn rm_has_prototype(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    Ok(Value::Bool(method_prototype(&f).is_some()))
}

/// `common.prototype` of the reflected method as seen from the reflected
/// class: a method inherited from a parent that satisfies an interface the
/// child implements is copied into the child with that interface method as
/// its prototype (`do_inheritance_check_on_method`).
fn method_prototype(f: &FnRef) -> Option<Rc<Method>> {
    let m = f.method.as_ref()?;
    match &f.class {
        Some(c) => super::order::prototype_in(m, c),
        None => super::order::prototype(m),
    }
}

fn rm_get_prototype(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    match method_prototype(&f) {
        Some(p) => {
            let s = p.scope();
            method_value(vm, &p, &s)
        }
        None => {
            let cn = f.class.as_ref().map(|c| c.name.clone()).unwrap_or_default();
            Err(rexc(
                vm,
                &format!("Method {}::{}() does not have a prototype", cn, f.name()),
            ))
        }
    }
}

fn invoke_method(
    vm: &mut Vm,
    f: &FnRef,
    obj: Value,
    args: Vec<Value>,
    named: Vec<(ZStr, Value)>,
    variadic: bool,
) -> VmResult<Value> {
    let Some(scope) = f.scope(vm) else {
        return Err(vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        ));
    };
    let fl = f.flags();
    if fl & flags::ABSTRACT != 0 {
        return Err(rexc(
            vm,
            &format!(
                "Trying to invoke abstract method {}::{}()",
                scope.name,
                f.name()
            ),
        ));
    }
    let this = if fl & flags::STATIC != 0 {
        if !obj.is_null() {
            let mn = if variadic {
                "ReflectionMethod::invoke"
            } else {
                "ReflectionMethod::invokeArgs"
            };
            vm.deprecated(&format!(
                "Calling {mn}() for static method {}::{}() does not need an object parameter",
                scope.name,
                f.name()
            ))?;
        }
        None
    } else {
        match obj.into_owned() {
            Owned::Object(o) => {
                if !object::class_of(&o).is_subclass_of(&scope) {
                    return Err(rexc(
                        vm,
                        "Given object is not an instance of the class this method was declared in",
                    ));
                }
                if let Some(orig) = &f.closure {
                    if !php_runtime::Obj::ptr_eq(orig, &o) {
                        let same = match (vm.closure_data(orig), vm.closure_data(&o)) {
                            (Some(x), Some(y)) => Func::ptr_eq(&x.func, &y.func),
                            _ => false,
                        };
                        if !same {
                            return Err(rexc(
                                vm,
                                "Given Closure is not the same as the reflected Closure",
                            ));
                        }
                    }
                    let mut call = vm
                        .closure_call(&o)
                        .unwrap_or_else(|| PendingCall::new(f.func.clone()));
                    // The method reflected is `Closure::__invoke`, which
                    // calls the closure.
                    call.set_invoked(&o);
                    bind_args(vm, &mut call, args, named)?;
                    return Ok(vm.call_pending(call)?.deref());
                }
                Some(o)
            }
            _ => {
                return Err(rexc(
                    vm,
                    &format!(
                        "Trying to invoke non static method {}::{}() without an object",
                        scope.name,
                        f.name()
                    ),
                ));
            }
        }
    };
    let called = match &this {
        Some(t) => object::class_of(t).clone(),
        None => f.class.clone().unwrap_or_else(|| scope.clone()),
    };
    let mut call = PendingCall {
        this,
        scope: Some(scope),
        called: Some(called),
        ..PendingCall::new(f.func.clone())
    };
    bind_args(vm, &mut call, args, named)?;
    Ok(vm.call_pending(call)?.deref())
}

/// `Z_PARAM_OBJECT_OR_NULL` for argument #1 of `invoke`/`invokeArgs`.
fn object_or_null(vm: &mut Vm, f: &FnRef, a: &Args, method: &str) -> VmResult<Value> {
    if f.flags() & flags::ABSTRACT != 0 {
        let scope = f.scope(vm).map(|c| c.name.clone()).unwrap_or_default();
        return Err(rexc(
            vm,
            &format!("Trying to invoke abstract method {}::{}()", scope, f.name()),
        ));
    }
    let v = a.at(0);
    if !v
        .ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::NULL | php_runtime::tymask::OBJECT)
    {
        return Err(vm.make_throw(
            "TypeError",
            &format!(
                "ReflectionMethod::{method}(): Argument #1 ($object) must be of type ?object, {} given",
                crate::typecheck::given_type(&v)
            ),
        ));
    }
    Ok(v)
}

fn rm_invoke(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    // php-src refuses an abstract method before it parses the arguments.
    if f.flags() & flags::ABSTRACT == 0 && !a.has(0) {
        return Err(vm.make_throw(
            "ArgumentCountError",
            "ReflectionMethod::invoke() expects at least 1 argument, 0 given",
        ));
    }
    let obj = object_or_null(vm, &f, a, "invoke")?;
    let args: Vec<Value> = a.values.iter().skip(1).cloned().collect();
    let named = std::mem::take(&mut a.named);
    invoke_method(vm, &f, obj, args, named, true)
}

fn rm_invoke_args(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    if f.flags() & flags::ABSTRACT == 0 && !a.has(1) {
        let n = usize::from(a.has(0));
        return Err(vm.make_throw(
            "ArgumentCountError",
            &format!("ReflectionMethod::invokeArgs() expects exactly 2 arguments, {n} given"),
        ));
    }
    let obj = object_or_null(vm, &f, a, "invokeArgs")?;
    let (args, named) = match a.at(1).into_owned() {
        Owned::Array(x) => split_args(vm, &x)?,
        v => {
            return Err(vm.make_throw(
                "TypeError",
                &format!(
                    "ReflectionMethod::invokeArgs(): Argument #2 ($args) must be of type array, {} given",
                    crate::typecheck::given_type(&Value::from(v))
                ),
            ))
        }
    };
    invoke_method(vm, &f, obj, args, named, false)
}

fn rm_get_closure(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let f = this_fn(vm, a)?;
    let scope = f.scope(vm);
    if f.flags() & flags::ABSTRACT != 0 {
        let name = scope.as_ref().map(|c| c.name.clone()).unwrap_or_default();
        return Err(rexc(
            vm,
            &format!(
                "Trying to create a closure from abstract method {}::{}()",
                name,
                f.name()
            ),
        ));
    }
    if f.flags() & flags::STATIC != 0 {
        let call = PendingCall {
            scope: scope.clone(),
            called: scope,
            ..PendingCall::new(f.func.clone())
        };
        return vm.make_closure_from_call(call);
    }
    let Some(Owned::Object(o)) = a.get(0).map(Value::into_owned) else {
        return Err(vm.make_throw(
            "ValueError",
            "ReflectionMethod::getClosure(): Argument #1 ($object) cannot be null for non-static methods",
        ));
    };
    if let Some(s) = &scope {
        if !object::class_of(&o).is_subclass_of(s) {
            return Err(rexc(
                vm,
                "Given object is not an instance of the class this method was declared in",
            ));
        }
    }
    if f.closure.is_some() && object::class_of(&o).lc_name.as_bytes() == b"closure" {
        return Ok(Value::Object(o));
    }
    let called = object::class_of(&o).clone();
    let call = PendingCall {
        this: Some(o),
        scope,
        called: Some(called),
        ..PendingCall::new(f.func.clone())
    };
    vm.make_closure_from_call(call)
}

fn rm_set_accessible(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    vm.deprecated("Method ReflectionMethod::setAccessible() is deprecated since 8.5, as it has no effect since PHP 8.1")?;
    Ok(Value::Null)
}

fn clone_error(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Err(rexc(vm, "Cannot clone object using __clone()"))
}

/// Registers `ReflectionFunctionAbstract`.
pub(crate) fn register_abstract(vm: &mut Vm) {
    let cls = ClassBuilder::new("ReflectionFunctionAbstract")
        .hooks(super::constant::hooks())
        .flags(
            cflags::ABSTRACT
                | cflags::EXPLICIT_ABSTRACT
                | cflags::NOT_SERIALIZABLE
                | cflags::NO_CLONE,
        )
        .implements(vm, &["Reflector"])
        .prop("name", RO, Some("string"), None)
        .method("__clone(): void", PRIV, clone_error)
        .method("inNamespace(): bool", PUB, rf_in_ns)
        .method("isClosure(): bool", PUB, rf_is_closure)
        .method("isDeprecated(): bool", PUB, rf_is_deprecated)
        .method(
            "isInternal(): bool",
            PUB | crate::func::flags::PURE,
            rf_is_internal,
        )
        .method(
            "isUserDefined(): bool",
            PUB | crate::func::flags::PURE,
            rf_is_user,
        )
        .method("isGenerator(): bool", PUB, rf_is_generator)
        .method(
            "isVariadic(): bool",
            PUB | crate::func::flags::PURE,
            rf_is_variadic,
        )
        .method("isStatic(): bool", PUB | flags::PURE, rf_is_static)
        .method("getClosureThis(): ?object", PUB, rf_get_closure_this)
        .method(
            "getClosureScopeClass(): ?ReflectionClass",
            PUB,
            rf_get_closure_scope_class,
        )
        .method(
            "getClosureCalledClass(): ?ReflectionClass",
            PUB,
            rf_get_closure_called_class,
        )
        .method(
            "getClosureUsedVariables(): array",
            PUB,
            rf_get_closure_used_variables,
        )
        .method(
            "getDocComment(): string|false",
            PUB | flags::PURE,
            rf_get_doc_comment,
        )
        .method(
            "getEndLine(): int|false",
            PUB | flags::PURE,
            rf_get_end_line,
        )
        .method(
            "getExtension(): ?ReflectionExtension",
            PUB,
            rf_get_extension,
        )
        .method(
            "getExtensionName(): string|false",
            PUB,
            rf_get_extension_name,
        )
        .method(
            "getFileName(): string|false",
            PUB | flags::PURE,
            rf_get_file_name,
        )
        .method("getName(): string", PUB | flags::PURE, rf_get_name)
        .method(
            "getNamespaceName(): string",
            PUB | crate::func::flags::PURE,
            rf_get_ns,
        )
        .method(
            "getNumberOfParameters(): int",
            PUB | crate::func::flags::PURE,
            rf_num_params,
        )
        .method(
            "getNumberOfRequiredParameters(): int",
            PUB | crate::func::flags::PURE,
            rf_num_required,
        )
        .method(
            "getParameters(): array",
            PUB | crate::func::flags::PURE,
            rf_get_parameters,
        )
        .method(
            "getShortName(): string",
            PUB | flags::PURE,
            rf_get_short_name,
        )
        .method(
            "getStartLine(): int|false",
            PUB | flags::PURE,
            rf_get_start_line,
        )
        .method("getStaticVariables(): array", PUB, rf_get_static_variables)
        .method("returnsReference(): bool", PUB, rf_returns_ref)
        .method(
            "hasReturnType(): bool",
            PUB | crate::func::flags::PURE,
            rf_has_return_type,
        )
        .method(
            "getReturnType(): ?ReflectionType",
            PUB | crate::func::flags::PURE,
            rf_get_return_type,
        )
        .method(
            "hasTentativeReturnType(): bool",
            PUB,
            rf_has_tentative_return_type,
        )
        .method(
            "getTentativeReturnType(): ?ReflectionType",
            PUB,
            rf_get_tentative_return_type,
        )
        .method(
            "getAttributes(?string $name = null, int $flags = 0): array",
            // Pure (`calls::pure_args`): without its frame, it declines what
            // would autoload.
            PUB | crate::func::flags::PURE,
            rf_get_attributes,
        )
        .register(vm);
    // (Inherited by `ReflectionFunction` and `ReflectionMethod`.)
    super::set_getters(
        &cls,
        &[
            ("getname", rf_name_of),
            ("isstatic", rf_is_static_of),
            ("getattributes", rf_no_attributes_of),
        ],
    );
}

/// [`with_this_fn`](super::with_this_fn) for a [`GetterFn`]: `f` of the
/// function `o` reflects, `None` for another kind of reflection state.
fn with_fn_of<R>(o: &Obj, f: impl FnOnce(&FnRef) -> R) -> Option<R> {
    crate::object::internal::<Refl, _>(o, |r| match r {
        Refl::Function(func) => Some(f(func)),
        _ => None,
    })
    .flatten()
}

/// [`rf_get_attributes`] as a [`GetterFn`], of a user function without any.
fn rf_no_attributes_of(o: &Obj) -> Option<Value> {
    with_fn_of(o, |f| {
        f.closure.is_none() && matches!(&f.func, Func::User(u) if u.attributes.is_empty())
    })?
    .then(Value::empty_array)
}

/// [`rf_get_name`] as a [`GetterFn`].
fn rf_name_of(o: &Obj) -> Option<Value> {
    with_fn_of(o, |f| Value::Str(f.name()))
}

/// [`rf_is_static`] as a [`GetterFn`].
fn rf_is_static_of(o: &Obj) -> Option<Value> {
    with_fn_of(o, |f| Value::Bool(f.flags() & flags::STATIC != 0))
}

/// The [`rm_bool!`] tests as [`GetterFn`]s.
fn rm_flag_of(o: &Obj, flag: u32) -> Option<Value> {
    with_fn_of(o, |f| Value::Bool(f.flags() & flag != 0))
}
fn rm_is_public_of(o: &Obj) -> Option<Value> {
    rm_flag_of(o, flags::PUBLIC)
}
fn rm_is_private_of(o: &Obj) -> Option<Value> {
    rm_flag_of(o, flags::PRIVATE)
}
fn rm_is_protected_of(o: &Obj) -> Option<Value> {
    rm_flag_of(o, flags::PROTECTED)
}
fn rm_is_abstract_of(o: &Obj) -> Option<Value> {
    rm_flag_of(o, flags::ABSTRACT)
}
fn rm_is_final_of(o: &Obj) -> Option<Value> {
    rm_flag_of(o, flags::FINAL)
}

/// Registers `ReflectionFunction`.
pub(crate) fn register_function(vm: &mut Vm) {
    ClassBuilder::new("ReflectionFunction")
        .extends(vm, "ReflectionFunctionAbstract")
        .flags(cflags::NOT_SERIALIZABLE | cflags::NO_CLONE)
        .constant("IS_DEPRECATED", Value::Int(super::acc::DEPRECATED))
        .method("__construct(Closure|string $function)", PUB, rf_construct)
        .method("__toString(): string", PUB, rf_to_string)
        .method("isAnonymous(): bool", PUB, rf_is_anonymous)
        .method("isDisabled(): bool", PUB, rf_is_disabled)
        .method("invoke(mixed ...$args): mixed", PUB, rf_invoke)
        .method("invokeArgs(array $args): mixed", PUB, rf_invoke_args)
        .method("getClosure(): Closure", PUB, rf_get_closure)
        .register(vm);
}

/// Registers `ReflectionMethod`.
pub(crate) fn register_method(vm: &mut Vm) {
    let cls = ClassBuilder::new("ReflectionMethod")
        .extends(vm, "ReflectionFunctionAbstract")
        .flags(cflags::NOT_SERIALIZABLE | cflags::NO_CLONE)
        .prop("class", RO, Some("string"), None)
        .constant("IS_STATIC", Value::Int(16))
        .constant("IS_PUBLIC", Value::Int(1))
        .constant("IS_PROTECTED", Value::Int(2))
        .constant("IS_PRIVATE", Value::Int(4))
        .constant("IS_ABSTRACT", Value::Int(64))
        .constant("IS_FINAL", Value::Int(32))
        .method(
            "__construct(object|string $objectOrMethod, ?string $method = null)",
            PUB,
            rm_construct,
        )
        .method(
            "createFromMethodName(string $method): static",
            STAT,
            rm_create_from_method_name,
        )
        .method("__toString(): string", PUB, rf_to_string)
        .method(
            "isPublic(): bool",
            PUB | crate::func::flags::PURE,
            rm_is_public,
        )
        .method(
            "isPrivate(): bool",
            PUB | crate::func::flags::PURE,
            rm_is_private,
        )
        .method(
            "isProtected(): bool",
            PUB | crate::func::flags::PURE,
            rm_is_protected,
        )
        .method(
            "isAbstract(): bool",
            PUB | crate::func::flags::PURE,
            rm_is_abstract,
        )
        .method(
            "isFinal(): bool",
            PUB | crate::func::flags::PURE,
            rm_is_final,
        )
        .method(
            "isConstructor(): bool",
            PUB | crate::func::flags::PURE,
            rm_is_ctor,
        )
        .method("isDestructor(): bool", PUB, rm_is_dtor)
        .method(
            "getClosure(?object $object = null): Closure",
            PUB,
            rm_get_closure,
        )
        .method(
            "getModifiers(): int",
            PUB | crate::func::flags::PURE,
            rm_get_modifiers,
        )
        .method(
            "invoke(@unchecked @self-counted ?object $object, mixed ...$args): mixed",
            PUB,
            rm_invoke,
        )
        .method(
            "invokeArgs(@unchecked @self-counted ?object $object, @unchecked @self-counted array $args): mixed",
            PUB,
            rm_invoke_args,
        )
        .method(
            "getDeclaringClass(): ReflectionClass",
            PUB | flags::PURE,
            rm_get_declaring_class,
        )
        .method("getPrototype(): ReflectionMethod", PUB, rm_get_prototype)
        .method("hasPrototype(): bool", PUB, rm_has_prototype)
        .method(
            "setAccessible(bool $accessible): void",
            PUB,
            rm_set_accessible,
        )
        .register(vm);
    super::set_getters(
        &cls,
        &[
            ("ispublic", rm_is_public_of),
            ("isprivate", rm_is_private_of),
            ("isprotected", rm_is_protected_of),
            ("isabstract", rm_is_abstract_of),
            ("isfinal", rm_is_final_of),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::{builtin_return_is_tentative, TENTATIVE};
    use std::collections::BTreeMap;

    /// The methods each `*.stub.php` under `dir` marks
    /// `@tentative-return-type`, by lower-case class name in its namespace.
    fn stub_tentative(dir: &std::path::Path, out: &mut BTreeMap<String, Vec<String>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if p.is_dir() {
                stub_tentative(&p, out);
                continue;
            }
            if !p.to_string_lossy().ends_with(".stub.php") {
                continue;
            }
            let Ok(text) = std::fs::read(&p) else {
                continue;
            };
            let text = String::from_utf8_lossy(&text);
            let (mut ns, mut class) = (String::new(), None::<String>);
            let (mut doc, mut in_doc) = (None::<String>, false);
            for line in text.lines() {
                let t = line.trim();
                if in_doc {
                    doc.get_or_insert_with(String::new).push_str(t);
                    in_doc = !t.contains("*/");
                    continue;
                }
                if t.contains("/**") {
                    doc = Some(t.to_owned());
                    in_doc = !t.contains("*/");
                    continue;
                }
                let words: Vec<&str> = t
                    .split(|c: char| c.is_whitespace() || c == '(' || c == '{' || c == ';')
                    .filter(|w| !w.is_empty())
                    .collect();
                let mut i = 0;
                if words.first() == Some(&"namespace") {
                    ns = words
                        .get(1)
                        .filter(|w| !w.starts_with('{'))
                        .map_or(String::new(), |w| (*w).to_owned());
                    continue;
                }
                while matches!(
                    words.get(i),
                    Some(
                        &("final"
                            | "abstract"
                            | "readonly"
                            | "public"
                            | "protected"
                            | "private"
                            | "static")
                    )
                ) {
                    i += 1;
                }
                match words.get(i) {
                    Some(&("class" | "interface" | "trait" | "enum")) => {
                        if let Some(n) = words.get(i + 1) {
                            let n = n.trim_end_matches(':');
                            class = Some(if ns.is_empty() {
                                n.to_ascii_lowercase()
                            } else {
                                format!("{ns}\\{n}").to_ascii_lowercase()
                            });
                        }
                        doc = None;
                    }
                    Some(&"function") => {
                        let name = words.get(i + 1).map(|w| w.trim_start_matches('&'));
                        if let (Some(c), Some(n), Some(d)) = (&class, name, &doc) {
                            if d.contains("@tentative-return-type") {
                                out.entry(c.clone())
                                    .or_default()
                                    .push(n.to_ascii_lowercase());
                            }
                        }
                        doc = None;
                    }
                    _ if !t.is_empty()
                        && !t.starts_with('#')
                        && !t.starts_with("//")
                        && !t.starts_with('}') =>
                    {
                        doc = None;
                    }
                    _ => {}
                }
            }
        }
    }

    /// The table is the one the php-src stubs give (where the reference
    /// clone is present); a mismatch prints the table to paste.
    #[test]
    fn tentative_table_matches_the_stubs() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules/php-src");
        if !root.join("Zend").is_dir() {
            return;
        }
        let mut want = BTreeMap::new();
        stub_tentative(&root, &mut want);
        let have: BTreeMap<String, Vec<String>> = TENTATIVE
            .iter()
            .map(|(c, ms)| ((*c).to_owned(), ms.split(' ').map(str::to_owned).collect()))
            .collect();
        if have != want {
            for (c, ms) in &want {
                println!(
                    "    (\"{}\", \"{}\"),",
                    c.replace('\\', "\\\\"),
                    ms.join(" ")
                );
            }
            panic!("TENTATIVE differs from the stubs: the table to use is printed above");
        }
        // Sorted for the binary search.
        assert!(TENTATIVE
            .windows(2)
            .all(|w| w[0].0.as_bytes() < w[1].0.as_bytes()));
    }

    #[test]
    fn tentative_lookup() {
        // (php 8.5: `hasTentativeReturnType()` of each.)
        assert!(builtin_return_is_tentative(b"arrayiterator", b"current"));
        assert!(builtin_return_is_tentative(
            b"iteratoraggregate",
            b"getIterator"
        ));
        assert!(builtin_return_is_tentative(
            b"jsonserializable",
            b"jsonserialize"
        ));
        assert!(builtin_return_is_tentative(b"zendtestns\\foo", b"method"));
        assert!(!builtin_return_is_tentative(b"domnode", b"contains"));
        assert!(!builtin_return_is_tentative(
            b"domelement",
            b"toggleattribute"
        ));
        assert!(!builtin_return_is_tentative(b"stringable", b"__tostring"));
        assert!(!builtin_return_is_tentative(b"nosuchclass", b"current"));
    }
}
