/* The grammar of Nix 2.36.0 (src/libexpr/parser.y) without its C++ code. make.sh turns it into ../src/grammar.rs.

   The order of the rules and of the tokens is that of Nix: it decides the numbers of the states, and so the tokens that
   an error message expects. The action of a rule is its name in `Rule` of ../src/exact.rs. */
%skeleton "lalr1.cc"
%define parse.error detailed
%define api.value.type variant
%expect 0

%token End 0 "end of file"
%token Id "identifier"
%token Str "string"
%token IndStr "indented string"
%token Int "integer"
%token Float "floating-point literal"
%token Path "path"
%token HomePath "'~/…' path"
%token SearchPath "'<…>' path"
%token PathEnd "end of path"
%token Uri "URI"
%token If "'if'"
%token Then "'then'"
%token Else "'else'"
%token Assert "'assert'"
%token With "'with'"
%token Let "'let'"
%token In "'in'"
%token Rec "'rec'"
%token Inherit "'inherit'"
%token Eq "'=='"
%token Ne "'!='"
%token Le "'<='"
%token Ge "'>='"
%token Update "'//'"
%token Concat "'++'"
%token And "'&&'"
%token Or "'||'"
%token Implies "'->'"
%token OrWord "'or'"
%token PipeFrom "'<|'"
%token PipeInto "'|>'"
%token DollarCurly "'${'"
%token IndOpen "start of an indented string"
%token IndClose "end of an indented string"
%token Ellipsis "'...'"
%token ReplBindings "start of REPL bindings"
%token Lt "'<'"
%token Gt "'>'"
%token NotLevel "NOT"
%token Add "'+'"
%token Sub "'-'"
%token Mul "'*'"
%token Div "'/'"
%token Question "'?'"
%token NegateLevel "NEGATE"
%token Colon "':'"
%token At "'@'"
%token Semicolon "';'"
%token Not "'!'"
%token Dot "'.'"
%token Quote "'\"'"
%token ParenOpen "'('"
%token ParenClose "')'"
%token BraceOpen "'{'"
%token BraceClose "'}'"
%token BracketOpen "'['"
%token BracketClose "']'"
%token Assign "'='"
%token Comma "','"

%right Implies
%left Or
%left And
%nonassoc Eq Ne
%nonassoc Lt Gt Le Ge
%right Update
%left NotLevel
%left Add Sub
%left Mul Div
%right Concat
%nonassoc Question
%nonassoc NegateLevel

%%

start: expr { First } | ReplBindings binds1 { Never };

expr: expr_function { First };

expr_function
  : Id Colon expr_function { Lambda }
  | formal_set Colon expr_function { PatternLambda }
  | formal_set At Id Colon expr_function { PatternThenName }
  | Id At formal_set Colon expr_function { NameThenPattern }
  | Assert expr Semicolon expr_function { Assert }
  | With expr Semicolon expr_function { With }
  | Let binds In expr_function { LetIn }
  | expr_if { First };

expr_if
  : If expr Then expr Else expr { If }
  | expr_pipe_from { First }
  | expr_pipe_into { First }
  | expr_op { First };

expr_pipe_from
  : expr_op PipeFrom expr_pipe_from { Operator }
  | expr_op PipeFrom expr_op { Operator };

expr_pipe_into
  : expr_pipe_into PipeInto expr_op { PipeInto }
  | expr_op PipeInto expr_op { PipeInto };

expr_op
  : Not expr_op %prec NotLevel { Prefix }
  | Sub expr_op %prec NegateLevel { Prefix }
  | expr_op Eq expr_op { Operator }
  | expr_op Ne expr_op { Operator }
  | expr_op Lt expr_op { Operator }
  | expr_op Le expr_op { Swapped }
  | expr_op Gt expr_op { Swapped }
  | expr_op Ge expr_op { Operator }
  | expr_op And expr_op { Operator }
  | expr_op Or expr_op { Operator }
  | expr_op Implies expr_op { Operator }
  | expr_op Update expr_op { Operator }
  | expr_op Question attrpath { Has }
  | expr_op Add expr_op { Operator }
  | expr_op Sub expr_op { Operator }
  | expr_op Mul expr_op { Operator }
  | expr_op Div expr_op { Operator }
  | expr_op Concat expr_op { Operator }
  | expr_app { First };

expr_app
  : expr_app expr_select { Apply }
  | expr_select { Head };

expr_select
  : expr_simple Dot attrpath { Select }
  | expr_simple Dot attrpath OrWord expr_select { SelectOr }
  | expr_simple OrWord { OldOr }
  | expr_simple { First };

expr_simple
  : Id { Var }
  | Int { Leaf }
  | Float { Leaf }
  | Quote string_parts Quote { Second }
  | IndOpen ind_string_parts IndClose { Indented }
  | path_start PathEnd { First }
  | path_start string_parts_interpolated PathEnd { PathParts }
  | SearchPath { Leaf }
  | Uri { Text }
  | ParenOpen expr ParenClose { Second }
  | Let BraceOpen binds BraceClose { OldLet }
  | Rec BraceOpen binds BraceClose { RecSet }
  | BraceOpen binds1 BraceClose { Set }
  | BraceOpen BraceClose { EmptySet }
  | BracketOpen list BracketClose { Second };

string_parts
  : Str { Text }
  | string_parts_interpolated { First }
  | { NoText };

string_parts_interpolated
  : string_parts_interpolated Str { First }
  | string_parts_interpolated DollarCurly expr BraceClose { MorePart }
  | DollarCurly expr BraceClose { Part }
  | Str DollarCurly expr BraceClose { TextPart };

path_start
  : Path { Leaf }
  | HomePath { HomePath };

ind_string_parts
  : ind_string_parts IndStr { IndentedText }
  | ind_string_parts DollarCurly expr BraceClose { IndentedPart }
  | { NoPieces };

binds
  : binds1 { First }
  | { NoBindings };

binds1
  : binds1 attrpath Assign expr Semicolon { Binding }
  | binds Inherit attrs Semicolon { Inherit }
  | binds Inherit ParenOpen expr ParenClose attrs Semicolon { InheritFrom }
  | attrpath Assign expr Semicolon { FirstBinding };

attrs
  : attrs attr { MoreNames }
  | attrs string_attr { MoreStringNames }
  | { NoNames };

attrpath
  : attrpath Dot attr { MorePath }
  | attrpath Dot string_attr { MorePath }
  | attr { FirstPath }
  | string_attr { FirstPath };

attr
  : Id { First }
  | OrWord { First };

string_attr
  : Quote string_parts Quote { Second }
  | DollarCurly expr BraceClose { Second };

list
  : list expr_select { MoreItems }
  | { NoItems };

formal_set
  : BraceOpen formals Comma Ellipsis BraceClose { Second }
  | BraceOpen Ellipsis BraceClose { NoFormals }
  | BraceOpen formals Comma BraceClose { Second }
  | BraceOpen formals BraceClose { Second }
  | BraceOpen BraceClose { NoFormals };

formals
  : formals Comma formal { MoreFormals }
  | formal { First };

formal
  : Id { Formal }
  | Id Question expr { FormalDefault };
